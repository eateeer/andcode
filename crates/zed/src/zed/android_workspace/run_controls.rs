use std::{
    env,
    path::{Path, PathBuf},
};

use super::build::{BuildEvent, BuildKind, BuildResult};
use anyhow::{Context as _, Result, bail, ensure};
use futures::{AsyncBufReadExt, AsyncRead, Stream, StreamExt, io::BufReader, stream};
use gpui::{AsyncApp, Entity, EventEmitter, Task, WeakEntity};
use serde::Deserialize;
use smol::process::Command;
use ui::{ContextMenu, IconPosition, PopoverMenu, prelude::*};
use util::ResultExt;
use workspace::{
    HideStatusItem, ItemHandle, StatusItemView, Toast, ToolRailLayout, Workspace,
    notifications::NotificationId,
};

#[derive(Clone, Debug, Deserialize)]
struct Variant {
    module: String,
    name: String,
    directory: PathBuf,
    debuggable: bool,
    #[serde(rename = "applicationId")]
    application_id: String,
}

impl Variant {
    fn label(&self) -> String {
        format!("{} · {}", self.module.trim_start_matches(':'), self.name)
    }

    fn assemble_task(&self) -> Result<String> {
        let mut chars = self.name.chars();
        let first = chars.next().context("Empty Gradle variant name")?;
        Ok(format!(
            "{}:assemble{}{}",
            self.module.trim_end_matches(':'),
            first.to_uppercase(),
            chars.as_str()
        ))
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Device {
    pub(super) serial: String,
    pub(super) label: String,
    pub(super) online: bool,
}

pub(super) fn adb() -> PathBuf {
    let sdk_dirs = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].map(env::var_os);
    sdk_dirs
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .chain(env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Android/sdk")))
        .map(|sdk| {
            sdk.join(if cfg!(windows) {
                "platform-tools/adb.exe"
            } else {
                "platform-tools/adb"
            })
        })
        .find(|path| path.is_file())
        .unwrap_or_else(|| "adb".into())
}

pub(super) async fn output(command: &mut Command, operation: &str) -> Result<String> {
    let result = command
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("Could not start {operation}"))?;
    if !result.status.success() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        let tail: Vec<_> = combined
            .lines()
            .rev()
            .filter(|line| !line.is_empty())
            .take(18)
            .collect();
        bail!(
            "{operation} failed ({})\n{}",
            result.status,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
}

async fn devices() -> Result<Vec<Device>> {
    let text = output(
        Command::new(adb()).args(["devices", "-l"]),
        "ADB device discovery",
    )
    .await?;
    Ok(text
        .lines()
        .skip_while(|line| !line.starts_with("List of devices attached"))
        .skip(1)
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            let serial = columns.next()?.to_owned();
            let state = columns.next()?;
            let label = columns
                .find_map(|value| value.strip_prefix("model:"))
                .unwrap_or(&serial)
                .replace('_', " ");
            Some(Device {
                serial,
                label: if state == "device" {
                    label
                } else {
                    format!("{label} ({state})")
                },
                online: state == "device",
            })
        })
        .collect())
}

fn gradle(root: &Path) -> Command {
    let mut command = Command::new(root.join(if cfg!(windows) {
        "gradlew.bat"
    } else {
        "gradlew"
    }));
    command.current_dir(root).arg("--console=plain");
    command
}

fn output_lines(reader: impl AsyncRead + Unpin) -> impl Stream<Item = std::io::Result<String>> {
    stream::try_unfold(BufReader::new(reader), |mut reader| async move {
        let mut bytes = Vec::new();
        if reader.read_until(b'\n', &mut bytes).await? == 0 {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&bytes)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        Ok(Some((line, reader)))
    })
}

async fn gradle_output(
    command: &mut Command,
    operation: &str,
    mut on_output: impl FnMut(Vec<String>) -> Result<()>,
) -> Result<Vec<String>> {
    use std::process::Stdio;
    let mut child = command
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Could not start {operation}"))?;
    let stdout = output_lines(child.stdout.take().context("Missing Gradle stdout")?);
    let stderr = output_lines(child.stderr.take().context("Missing Gradle stderr")?);
    let lines = stream::select(
        stdout.map(|line| (true, line)),
        stderr.map(|line| (false, line)),
    )
    .ready_chunks(128);
    futures::pin_mut!(lines);
    let mut variants = Vec::new();
    while let Some(batch) = lines.next().await {
        let mut output = Vec::with_capacity(batch.len());
        for (stdout, line) in batch {
            let line = line?;
            if stdout && let Some(model) = line.strip_prefix("ZEDROID_VARIANT ") {
                variants.push(model.to_owned());
            } else {
                output.push(line);
            }
        }
        if !output.is_empty() {
            on_output(output)?;
        }
    }
    let status = child.status().await?;
    ensure!(status.success(), "{operation} failed ({status})");
    Ok(variants)
}

async fn variants(
    root: &Path,
    controls: &WeakEntity<RunControls>,
    cx: &mut AsyncApp,
) -> Result<Vec<Variant>> {
    let dir = tempfile::tempdir()?;
    let script = dir.path().join("zedroid-model.gradle");
    smol::fs::write(&script, include_str!("model.gradle")).await?;
    let models = gradle_output(
        gradle(root)
            .args(["--no-configuration-cache", "-I"])
            .arg(script)
            .arg("zedroidApplicationVariants"),
        "Gradle sync",
        |output| controls.update(cx, |_, cx| cx.emit(BuildEvent::Output(output))),
    )
    .await?;
    let mut variants = models
        .iter()
        .map(|model| serde_json::from_str::<Variant>(model))
        .collect::<Result<Vec<_>, _>>()?;
    variants.sort_by_key(|v| {
        (
            !v.debuggable,
            v.module != ":app",
            v.module.clone(),
            v.name.clone(),
        )
    });
    ensure!(
        !variants.is_empty(),
        "Gradle returned no runnable Android application variants"
    );
    Ok(variants)
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    serial: String,
    package: String,
}

impl Target {
    /// A different device or application starts a new deployment even if Stop is still available.
    fn matches_selection(&self, device: Option<&Device>, variant: Option<&Variant>) -> bool {
        device.is_some_and(|device| device.online && device.serial == self.serial)
            && variant.is_some_and(|variant| variant.application_id == self.package)
    }

    async fn adb(&self, args: &[&str]) -> Result<String> {
        output(
            Command::new(adb()).args(["-s", &self.serial]).args(args),
            &format!("adb {}", args.join(" ")),
        )
        .await
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuiltApks {
    application_id: String,
    elements: Vec<Apk>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Apk {
    output_file: PathBuf,
    filters: Vec<serde_json::Value>,
}

async fn install(variant: &Variant, serial: String) -> Result<Target> {
    let manifest = variant.directory.join("output-metadata.json");
    let metadata: BuiltApks = serde_json::from_slice(
        &smol::fs::read(&manifest)
            .await
            .with_context(|| format!("Cannot read {}", manifest.display()))?,
    )?;
    let apk = metadata
        .elements
        .iter()
        .find(|apk| apk.filters.is_empty())
        .context("This variant produces only filtered APKs. Select a universal APK variant.")?;
    let target = Target {
        serial,
        package: metadata.application_id,
    };
    ensure!(
        target
            .package
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
            && !target.package.is_empty(),
        "Invalid application ID in Gradle output"
    );
    let path = variant.directory.join(&apk.output_file);
    output(
        Command::new(adb())
            .args(["-s", &target.serial, "install", "-r"])
            .arg(path),
        "ADB install",
    )
    .await?;
    Ok(target)
}

async fn launch(target: &Target) -> Result<()> {
    let output = target
        .adb(&[
            "shell",
            "cmd",
            "package",
            "resolve-activity",
            "--brief",
            "-a",
            "android.intent.action.MAIN",
            "-c",
            "android.intent.category.LAUNCHER",
            &target.package,
        ])
        .await?;
    let component = output
        .lines()
        .last()
        .filter(|line| {
            line.split_once('/').is_some_and(|(pkg, class)| {
                pkg == target.package
                    && class
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$'))
            })
        })
        .context("No launcher activity in this variant")?;
    // adb shell joins its arguments before the device shell parses them.
    let component = format!("'{component}'");
    let message = target
        .adb(&["shell", "am", "start", "-S", "-n", &component])
        .await?;
    ensure!(!message.contains("Error"), "{message}");
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolbarAction {
    Build,
    Sync,
    Run,
}

enum Phase {
    Syncing,
    Building,
    Installing,
    // Stop must address the pending launch even when another target was previously active.
    Launching(Target),
    Stopping,
}

impl Phase {
    /// Describes a cancelled local task without implying that the running app was stopped.
    fn cancelled_label(&self) -> &'static str {
        match self {
            Self::Syncing => "Gradle sync cancelled",
            Self::Building => "Build cancelled",
            Self::Installing => "Installation cancelled",
            Self::Launching(_) | Self::Stopping => "Run cancelled",
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Syncing => "Syncing…",
            Self::Building => "Building…",
            Self::Installing => "Installing…",
            Self::Launching(_) => "Launching…",
            Self::Stopping => "Stopping…",
        }
    }
}

pub(super) struct RunControls {
    pub(super) workspace: WeakEntity<Workspace>,
    pub(super) root: PathBuf,
    pub(super) devices: Vec<Device>,
    selected_serial: Option<String>,
    variants: Vec<Variant>,
    selected: Option<Variant>,
    active: Option<Target>,
    /// Cancel pending language discovery when this project leaves the workspace.
    _language_warmup: Task<()>,
    operation: Option<Task<()>>,
    progress: Option<Phase>,
    // Keep the last outcome visible after the transient progress and toast disappear.
    outcome: (SharedString, Color),
    refresh: Option<Task<()>>,
    pub(super) device_error: Option<String>,
}

impl EventEmitter<BuildEvent> for RunControls {}

impl RunControls {
    pub(super) fn new(workspace: &Workspace, root: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut controls = Self {
            workspace: workspace.weak_handle(),
            _language_warmup: Self::warm_java_language_server(workspace.project(), &root, cx),
            root,
            devices: Vec::new(),
            selected_serial: None,
            variants: Vec::new(),
            selected: None,
            active: None,
            operation: None,
            progress: None,
            outcome: ("Ready to run".into(), Color::Muted),
            refresh: None,
            device_error: None,
        };
        controls.refresh_devices(cx);
        controls
    }

    /// JDT can restore its Gradle model. Kotlin starts on the first Kotlin buffer because
    /// starting it eagerly requests a fresh Gradle model even when no Kotlin file is open.
    fn warm_java_language_server(
        project: &Entity<project::Project>,
        root: &Path,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        use futures::StreamExt as _;
        let Some(tree) = project
            .read(cx)
            .visible_worktrees(cx)
            .find(|tree| tree.read(cx).abs_path().as_ref() == root)
        else {
            return Task::ready(());
        };
        let Some(scan) = tree.read(cx).as_local().map(|local| local.scan_complete()) else {
            return Task::ready(());
        };
        let registry = project.read(cx).languages().clone();
        let store = project.read(cx).lsp_store().downgrade();
        let tree = tree.downgrade();
        cx.spawn(async move |_, cx| {
            scan.await;
            let Ok(snapshot) = tree.read_with(cx, |tree, _| tree.snapshot()) else {
                return;
            };
            let worktree_id = snapshot.id();
            let source = cx
                .background_spawn(async move {
                    snapshot.files(false, 0).find_map(|entry| {
                        if entry.is_external
                            || entry.is_private
                            || entry.is_fifo
                            || entry.path.extension() != Some("java")
                        {
                            return None;
                        }
                        entry.path.parent().map(|parent| parent.into_arc())
                    })
                })
                .await;
            let Some(path) = source else { return };
            let name = "Java";
            let mut changes = registry.subscribe();
            loop {
                if registry.available_language_for_name(name).is_some()
                    && !registry.lsp_adapters(&name.into()).is_empty()
                {
                    if let Some(language) = registry.language_for_name(name).await.log_err() {
                        store
                            .update(cx, |store, cx| {
                                store.warm_language_servers(
                                    project::ProjectPath { worktree_id, path },
                                    &language,
                                    cx,
                                )
                            })
                            .log_err();
                    }
                    break;
                }
                if changes.next().await.is_none() {
                    break;
                }
            }
        })
    }

    pub(super) fn refresh_devices(&mut self, cx: &mut Context<Self>) {
        if self.refresh.is_some() {
            return;
        }
        self.refresh = Some(cx.spawn(async |this, cx| {
            let result = devices().await;
            this.update(cx, |this, cx| {
                this.refresh.take();
                match result {
                    Ok(devices) => {
                        if this.devices == devices && this.device_error.is_none() {
                            return;
                        }
                        if this.selected_serial.is_none() {
                            this.selected_serial = devices
                                .iter()
                                .find(|device| device.online)
                                .map(|device| device.serial.clone());
                        }
                        this.devices = devices;
                        this.device_error = None;
                    }
                    Err(err) => {
                        this.devices.clear();
                        this.device_error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    pub(super) fn selected_device(&self) -> Option<&Device> {
        self.devices
            .iter()
            .find(|device| Some(&device.serial) == self.selected_serial.as_ref() && device.online)
    }

    pub(super) fn select_device(&mut self, serial: String, cx: &mut Context<Self>) {
        self.selected_serial = Some(serial);
        cx.notify();
    }

    pub(super) fn packages(&self) -> impl Iterator<Item = &str> {
        self.variants
            .iter()
            .map(|variant| variant.application_id.as_str())
    }

    fn report(&mut self, message: String, cx: &mut Context<Self>) {
        self.outcome = (
            message
                .lines()
                .next()
                .unwrap_or("Run failed")
                .to_owned()
                .into(),
            Color::Error,
        );
        cx.notify();
        self.workspace
            .update(cx, |workspace, cx| workspace.show_error(message, cx))
            .log_err();
    }

    fn trusted(&self, cx: &mut Context<Self>) -> bool {
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let project = workspace.read(cx).project().read(cx);
        let store = project.worktree_store();
        let tree = project
            .visible_worktrees(cx)
            .find(|tree| tree.read(cx).abs_path().as_ref() == self.root.as_path());
        tree.is_some_and(|tree| {
            let id = tree.read(cx).id();
            project::trusted_worktrees::TrustedWorktrees::try_get_global(cx)
                .is_some_and(|trust| trust.update(cx, |trust, cx| trust.can_trust(&store, id, cx)))
        })
    }

    /// Gradle sync and manual selection must point the Java index at the same run configuration.
    fn select_variant(&mut self, variant: Variant, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            let project = workspace.read(cx).project().read(cx);
            let store = project.lsp_store();
            let tree = project
                .visible_worktrees(cx)
                .find(|tree| tree.read(cx).abs_path().as_ref() == self.root.as_path());
            if let Some(tree) = tree {
                language_extension::select_android_jdt_variant(
                    &store,
                    &tree,
                    &variant.module,
                    &variant.name,
                    cx,
                );
            }
        }
        self.selected = Some(variant);
        cx.notify();
    }

    pub(super) fn run(&mut self, cx: &mut Context<Self>) {
        self.start(ToolbarAction::Run, cx);
    }

    pub(super) fn build(&mut self, cx: &mut Context<Self>) {
        self.start(ToolbarAction::Build, cx);
    }

    pub(super) fn sync(&mut self, cx: &mut Context<Self>) {
        self.start(ToolbarAction::Sync, cx);
    }

    pub(super) fn busy(&self) -> bool {
        self.operation.is_some()
    }

    fn start(&mut self, action: ToolbarAction, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            return;
        }
        if !self.trusted(cx) {
            self.report(
                "Trust this local Android project to run its Gradle wrapper.".into(),
                cx,
            );
            return;
        }
        let device = self.selected_device().cloned();
        if action == ToolbarAction::Run && device.is_none() {
            self.refresh_devices(cx);
            self.report("Select an online device in the device menu.".into(), cx);
            return;
        }
        let root = self.root.clone();
        cx.emit(BuildEvent::Started(if action == ToolbarAction::Sync {
            BuildKind::Sync
        } else {
            BuildKind::Build
        }));
        let old = self.selected.clone();
        let sync = action == ToolbarAction::Sync || old.is_none();
        self.progress = Some(if sync {
            Phase::Syncing
        } else {
            Phase::Building
        });
        cx.notify();
        self.operation = Some(cx.spawn(async move |this, cx| {
            let result: Result<String> = async {
                let variant = if sync {
                    let variants = variants(&root, &this, cx).await?;
                    this.update(cx, |this, cx| -> Result<_> {
                        // A user may choose another variant while Gradle enumerates the new model.
                        let selected = this
                            .selected
                            .as_ref()
                            .and_then(|current| {
                                variants.iter().find(|variant| {
                                    variant.module == current.module && variant.name == current.name
                                })
                            })
                            .or_else(|| variants.first())
                            .cloned()
                            .context("No application variant")?;
                        this.select_variant(selected.clone(), cx);
                        this.variants = variants;
                        if action != ToolbarAction::Sync {
                            this.progress = Some(Phase::Building);
                        }
                        Ok(selected)
                    })??
                } else {
                    old.context("Select a run configuration")?
                };
                if action == ToolbarAction::Sync {
                    return Ok(format!("Gradle synced · {}", variant.label()));
                }
                gradle_output(
                    gradle(&root).arg(variant.assemble_task()?),
                    "Gradle assemble",
                    |output| this.update(cx, |_, cx| cx.emit(BuildEvent::Output(output))),
                )
                .await?;
                if action == ToolbarAction::Build {
                    return Ok(format!("Built {}", variant.label()));
                }
                let serial = device.context("Device disconnected")?.serial;
                this.update(cx, |this, cx| {
                    cx.emit(BuildEvent::Finished(BuildResult::Succeeded));
                    this.progress = Some(Phase::Installing);
                    cx.notify();
                })?;
                let target = install(&variant, serial).await?;
                this.update(cx, |this, cx| {
                    this.progress = Some(Phase::Launching(target.clone()));
                    cx.notify();
                })?;
                launch(&target).await?;
                let message = format!("Started {}", target.package);
                this.update(cx, |this, _| this.active = Some(target))?;
                Ok(message)
            }
            .await;
            this.update(cx, |this, cx| this.finish(result, cx))
                .log_err();
        }));
    }

    fn finish(&mut self, result: Result<String>, cx: &mut Context<Self>) {
        if matches!(self.progress, Some(Phase::Building | Phase::Syncing)) {
            cx.emit(BuildEvent::Finished(match &result {
                Ok(_) => BuildResult::Succeeded,
                Err(error) => BuildResult::Failed(format!("{error:#}")),
            }));
        }
        self.operation = None;
        self.progress = None;
        match result {
            Ok(message) => {
                self.outcome = (message.clone().into(), Color::Success);
                self.workspace
                    .update(cx, |workspace, cx| {
                        workspace.show_toast(
                            Toast::new(NotificationId::unique::<RunControls>(), message).autohide(),
                            cx,
                        )
                    })
                    .log_err();
            }
            Err(err) => self.report(format!("{err:#}"), cx),
        }
        cx.notify();
    }

    pub(super) fn stop(&mut self, cx: &mut Context<Self>) {
        if matches!(self.progress, Some(Phase::Stopping)) {
            return;
        }
        self.operation.take();
        let target = match self.progress.take() {
            Some(Phase::Launching(target)) => target,
            Some(phase) => {
                if matches!(phase, Phase::Building | Phase::Syncing) {
                    cx.emit(BuildEvent::Finished(BuildResult::Cancelled));
                }
                self.outcome = (phase.cancelled_label().into(), Color::Muted);
                cx.notify();
                return;
            }
            None => {
                let Some(target) = self.active.clone() else {
                    return;
                };
                target
            }
        };
        self.progress = Some(Phase::Stopping);
        self.operation = Some(cx.spawn(async move |this, cx| {
            let result = target
                .adb(&["shell", "am", "force-stop", &target.package])
                .await;
            this.update(cx, |this, cx| {
                if result.is_ok() && this.active.as_ref() == Some(&target) {
                    this.active = None;
                }
                this.finish(result.map(|_| format!("Stopped {}", target.package)), cx);
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn device_menu(
        &self,
        entity: WeakEntity<Self>,
        rail: bool,
        cx: &App,
    ) -> PopoverMenu<ContextMenu> {
        let label = self
            .selected_device()
            .map(|device| device.label.clone())
            .unwrap_or_else(|| {
                self.selected_serial
                    .as_ref()
                    .map(|s| format!("{s} (disconnected)"))
                    .unwrap_or_else(|| "No devices".into())
            });
        let menu = PopoverMenu::new("android-devices");
        let menu = if rail {
            menu.trigger(super::tool_button(
                "Running Devices",
                IconName::StudioRunningDevices,
                cx,
            ))
        } else {
            menu.trigger(selector(
                "device",
                label,
                IconName::StudioPhone,
                super::studio_icon_color(cx),
                cx,
            ))
        };
        menu.menu(move |window, cx| {
            let controls = entity.upgrade()?;
            Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                let state = controls.read(cx);
                menu = menu.header("Deployment target");
                for device in &state.devices {
                    let serial = device.serial.clone();
                    let label = format!("{} · {}", device.label, serial);
                    let controls = controls.clone();
                    menu = if device.online {
                        menu.toggleable_entry(
                            label,
                            state.selected_serial.as_ref() == Some(&serial),
                            IconPosition::End,
                            None,
                            move |_, cx| {
                                controls.update(cx, |this, cx| {
                                    this.select_device(serial.clone(), cx);
                                })
                            },
                        )
                    } else {
                        menu.label(label)
                    };
                }
                if state.devices.is_empty() {
                    menu = menu.label(
                        state
                            .device_error
                            .clone()
                            .unwrap_or_else(|| "No connected devices".into()),
                    );
                }
                menu.separator()
                    .entry("Refresh devices", None, move |_, cx| {
                        controls.update(cx, |this, cx| this.refresh_devices(cx))
                    })
            }))
        })
    }

    pub(super) fn config_menu(
        &self,
        entity: WeakEntity<Self>,
        rail: bool,
        cx: &App,
    ) -> PopoverMenu<ContextMenu> {
        let label = self
            .selected
            .as_ref()
            .map(Variant::label)
            .unwrap_or_else(|| "Run configuration".into());
        let menu = PopoverMenu::new("android-configurations");
        let menu = if rail {
            menu.trigger(super::tool_button(
                "Build Variants",
                IconName::StudioBuildVariants,
                cx,
            ))
        } else {
            menu.trigger(selector(
                "variant",
                label,
                IconName::StudioAndroid,
                Color::Custom(gpui::rgb(0x3ddc84).into()),
                cx,
            ))
        };
        menu.menu(move |window, cx| {
            let controls = entity.upgrade()?;
            Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                menu = menu.header("Run configurations");
                for variant in controls.read(cx).variants.clone() {
                    let selected = controls.read(cx).selected.as_ref().is_some_and(|current| {
                        current.name == variant.name && current.module == variant.module
                    });
                    let controls = controls.clone();
                    menu = menu.toggleable_entry(
                        variant.label(),
                        selected,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            controls.update(cx, |this, cx| {
                                this.select_variant(variant.clone(), cx);
                            })
                        },
                    );
                }
                menu.separator()
                    .entry("Sync project with Gradle files", None, move |_, cx| {
                        controls.update(cx, |this, cx| this.start(ToolbarAction::Sync, cx))
                    })
            }))
        })
    }
}

fn selector(id: &'static str, label: String, icon: IconName, color: Color, cx: &App) -> Button {
    Button::new(id, label)
        .label_size(LabelSize::Small)
        .start_icon(Icon::new(icon).size(IconSize::Small).color(color))
        .end_icon(
            Icon::new(IconName::ChevronDown)
                .size(IconSize::XSmall)
                .color(super::studio_icon_color(cx)),
        )
}

/// Uses the Studio artwork for the idle Run and Stop controls.
fn studio_action_icon(asset: &'static str, cx: &App) -> impl IntoElement {
    let suffix = if cx.theme().appearance().is_light() {
        ""
    } else {
        "_dark"
    };
    gpui::img(format!("icons/studio/{asset}{suffix}.svg"))
        .size(rems_from_px(18_f32))
        .flex_none()
}

fn run_button(
    id: &'static str,
    label: &'static str,
    icon: impl IntoElement,
    disabled: bool,
) -> ui::ButtonLike {
    ui::ButtonLike::new(id)
        .aria_label(label)
        .tooltip(ui::Tooltip::text(label))
        .width(px(28.))
        .height(px(28.).into())
        .disabled(disabled)
        .opacity(if disabled { 0.4 } else { 1. })
        .child(icon)
}

impl Render for RunControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.progress.is_some();
        let (label, icon) = if let Some(phase) = &self.progress {
            (
                phase.label(),
                ui::SpinnerLabel::new()
                    .color(Color::Accent)
                    .into_any_element(),
            )
        } else if self.active.as_ref().is_some_and(|target| {
            target.matches_selection(self.selected_device(), self.selected.as_ref())
        }) {
            (
                "Rerun",
                Icon::new(IconName::Rerun)
                    .size(IconSize::Small)
                    .color(Color::Success)
                    .into_any_element(),
            )
        } else {
            ("Run", studio_action_icon("run", cx).into_any_element())
        };
        h_flex()
            .gap_1()
            .child(self.device_menu(cx.weak_entity(), false, cx))
            .child(self.config_menu(cx.weak_entity(), false, cx))
            .child(
                run_button("android-run", label, icon, busy)
                    .tooltip(ui::Tooltip::for_action_title(label, &super::Run))
                    .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
            )
            .when(busy || self.active.is_some(), |row| {
                row.child(
                    run_button(
                        "android-stop",
                        "Stop",
                        studio_action_icon("stop", cx),
                        matches!(self.progress, Some(Phase::Stopping)),
                    )
                    .tooltip(ui::Tooltip::for_action_title("Stop", &super::Stop))
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            })
            .child(div().mx_1().w_px().h_4().bg(cx.theme().colors().border))
            .child(
                super::tool_button("Gradle Sync", IconName::StudioGradleSync, cx)
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.start(ToolbarAction::Sync, cx))),
            )
            .child(
                super::tool_button("Search Everywhere", IconName::MagnifyingGlass, cx)
                    .tooltip(ui::Tooltip::for_action_title(
                        "Search Everywhere",
                        &super::SearchEverywhere,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(super::SearchEverywhere), cx)
                    }),
            )
            .child(
                super::tool_button("Settings", IconName::Settings, cx).on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(zed_actions::OpenSettings), cx)
                }),
            )
    }
}

/// Reads the current layout on render so switching projects also switches the status source.
pub(super) struct RunStatusItem(pub(super) Entity<Option<ToolRailLayout>>);

impl Render for RunStatusItem {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(controls) = self
            .0
            .read(cx)
            .as_ref()
            .and_then(|layout| layout.title_bar.clone().downcast::<RunControls>().ok())
        else {
            return gpui::Empty.into_any_element();
        };
        let controls = controls.read(cx);
        let (message, color) = match &controls.progress {
            Some(phase) => (phase.label().into(), Color::Accent),
            None => controls.outcome.clone(),
        };
        h_flex()
            .id("android-run-status")
            .role(gpui::Role::Status)
            .aria_label(message.clone())
            // Leave room for the editor indicators when a Gradle error includes a long path.
            .max_w(window.viewport_size().width / 3.)
            .min_w_0()
            .gap_1()
            .when(controls.progress.is_some(), |row| {
                row.child(ui::SpinnerLabel::new().size(LabelSize::Small))
            })
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(color)
                    .truncate(),
            )
            .into_any_element()
    }
}

impl StatusItemView for RunStatusItem {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Visibility follows the Android workspace layout.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn build_output_streams_both_pipes_and_preserves_variant_records() -> Result<()> {
        smol::block_on(async {
            let mut output = Vec::new();
            let models = gradle_output(
                Command::new("sh").args([
                    "-c",
                    "echo progress; echo diagnostic >&2; echo 'ZEDROID_VARIANT {}'",
                ]),
                "Test Gradle",
                |batch| {
                    output.extend(batch);
                    Ok(())
                },
            )
            .await?;
            output.sort();
            assert_eq!(output, ["diagnostic", "progress"]);
            assert_eq!(models, ["{}"]);
            let mut output = Vec::new();
            let failure = gradle_output(
                Command::new("sh").args(["-c", "echo 'startup failed:' >&2; exit 1"]),
                "Test Gradle",
                |batch| {
                    output.extend(batch);
                    Ok(())
                },
            )
            .await;
            assert!(failure.is_err());
            assert_eq!(output, ["startup failed:"]);
            Ok(())
        })
    }

    /// Rerun belongs to the deployed application on its specific device.
    #[test]
    fn rerun_follows_the_selected_deployment_target() {
        let target = Target {
            serial: "phone".into(),
            package: "example.app".into(),
        };
        let mut device = Device {
            serial: target.serial.clone(),
            label: "Phone".into(),
            online: true,
        };
        let mut variant = Variant {
            module: ":app".into(),
            name: "debug".into(),
            directory: PathBuf::new(),
            debuggable: true,
            application_id: target.package.clone(),
        };
        assert!(target.matches_selection(Some(&device), Some(&variant)));
        assert!(!target.matches_selection(None, Some(&variant)));
        assert!(!target.matches_selection(Some(&device), None));
        device.online = false;
        assert!(!target.matches_selection(Some(&device), Some(&variant)));
        device.online = true;
        device.serial = "tablet".into();
        assert!(!target.matches_selection(Some(&device), Some(&variant)));
        device.serial = target.serial.clone();
        variant.application_id = "example.other".into();
        assert!(!target.matches_selection(Some(&device), Some(&variant)));
    }
}
