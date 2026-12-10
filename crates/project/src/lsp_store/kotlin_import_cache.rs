//! Restore the bundled Kotlin server's exported workspace while Gradle inputs still match.

use anyhow::{Context as _, Result, ensure};
use gpui::{AppContext, AsyncApp, Task, WeakEntity};
use lsp::{ExecuteCommandParams, LanguageServer, Uri};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::{NamedTempFile, TempDir};
use util::ResultExt as _;
use walkdir::WalkDir;
use worktree::{PathChange, Worktree, WorktreeId};

use super::{LanguageServerSelector, LanguageServerStartMode};
use crate::{LspStore, ProjectPath};

/// Store the model and the evidence used to validate it in one atomically published file.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    inputs: String,
    library_state: Vec<bool>,
    model: Value,
}

/// Each language-server connection reads and exports its own workspace.json. Concurrent
/// windows therefore cannot rewrite a model that another JSON importer is still reading.
struct Cache {
    root: PathBuf,
    gradle_home: PathBuf,
    snapshot: PathBuf,
    directory: TempDir,
    inputs: String,
    restored: bool,
}

/// The server can complete import immediately after initialize, before it enters LspStore.
pub(super) struct Session {
    cache: Arc<Cache>,
    events: async_channel::Receiver<ImportEvent>,
}

/// Only a successful import of the configured Gradle root may populate the cache.
enum ImportEvent {
    GradleReady,
    JsonReady,
    Failed,
    InputsChanged,
}

/// JetBrains reports success per folder, including failures in an otherwise finished cycle.
enum ImportState {}
impl lsp::notification::Notification for ImportState {
    type Params = Value;
    const METHOD: &'static str = "intellij/workspaceImportState";
}

/// Generated build trees contain copies of inputs and should never invalidate their own model.
fn ignored(path: &Path) -> bool {
    path.components().any(|part| {
        matches!(
            part.as_os_str().to_str(),
            Some(".git" | ".gradle" | ".kotlin" | ".cxx" | "build" | "node_modules")
        )
    })
}

/// Source edits are handled by the analyzer. Build logic, local dependencies and source-set
/// layout can change the classpath or which files belong to a Kotlin module.
fn model_input(path: &Path) -> bool {
    if ignored(path) {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    name.ends_with(".gradle")
        || name.ends_with(".gradle.kts")
        || name.ends_with(".toml")
        || matches!(
            name,
            "gradlew"
                | "gradlew.bat"
                | "gradle.properties"
                | "local.properties"
                | "gradle.lockfile"
                | "gradle-wrapper.properties"
                | "gradle-wrapper.jar"
                | "dependency_replace.json"
                | "AndroidManifest.xml"
        )
        || path
            .ancestors()
            .any(|p| p.ends_with("buildSrc/src") || p.ends_with("build-logic/src"))
        || matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("jar" | "aar")
        )
}

/// New source roots must also be noticed when a cached workspace is already open.
fn source_set_directory(path: &Path) -> bool {
    path.parent()
        .and_then(Path::parent)
        .is_some_and(|p| p.ends_with("src"))
}

/// Hash file contents in deterministic path order. Maven/Gradle user preferences are outside
/// the checkout, as are convention scripts in the Gradle user home's init.d directory.
fn fingerprint(root: &Path, gradle_home: &Path) -> Result<String> {
    let mut files = vec![
        gradle_home.join("gradle.properties"),
        gradle_home.join("init.gradle"),
        gradle_home.join("init.gradle.kts"),
    ];
    let init = gradle_home.join("init.d");
    if init.try_exists()? {
        for item in fs::read_dir(init)? {
            let path = item?.path();
            if path.is_file() && model_input(Path::new(path.file_name().unwrap_or_default())) {
                files.push(path);
            }
        }
    }
    let mut hash = Sha256::new();
    for entry in WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !entry.file_type().is_dir()
                || !ignored(Path::new(entry.file_name()))
        })
    {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(root)?;
        if entry.file_type().is_dir() {
            // The import may only list source roots that existed at sync time.
            if source_set_directory(relative) {
                hash.update(relative.as_os_str().as_encoded_bytes());
                hash.update([0]);
            }
        } else if model_input(relative) {
            files.push(path.to_owned());
        }
    }
    files.sort();
    for path in files {
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update([0]);
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let mut content = Sha256::new();
                io::copy(&mut fs::File::open(&path)?, &mut content)?;
                hash.update(content.finalize());
            }
            Err(e) if e.kind() == ErrorKind::NotFound => hash.update([0]),
            Err(e) => return Err(e.into()),
            _ => anyhow::bail!("Unsupported Gradle input {}", path.display()),
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Both module and library paths can use the exporter's portable home-directory prefix.
fn exported_path(path: &str, directory: &Path) -> PathBuf {
    if let Some(relative) = path.strip_prefix("<HOME>/") {
        paths::home_dir().join(relative)
    } else {
        directory.join(path)
    }
}

/// Gradle clean or eviction can remove classpath artifacts independently of the build scripts.
/// The exporter encodes paths inside the user's home as <HOME>/... .
fn library_state(model: &Value, directory: &Path) -> Result<Vec<bool>> {
    let mut state = Vec::new();
    for library in model["libraries"].as_array().into_iter().flatten() {
        for entry in library["roots"].as_array().into_iter().flatten() {
            let path = entry["path"]
                .as_str()
                .context("Missing Kotlin library path")?;
            let path = exported_path(path, directory);
            state.push(path.try_exists()?);
        }
    }
    Ok(state)
}

impl Cache {
    /// Key by checkout, actual Kotlin distribution, effective initialization options and
    /// toolchain environment so they cannot share incompatible Gradle models.
    fn open(root: PathBuf, gradle_home: PathBuf, identity: Value, bundle: PathBuf) -> Result<Self> {
        let mut key = Sha256::new();
        key.update(b"andcode-kotlin-workspace-v1");
        key.update(serde_json::to_vec(&identity)?);
        key.update(fs::read(bundle.join("kotlin/build.txt"))?);
        let parent = paths::languages_dir()
            .join("kotlin-workspaces")
            .join(format!("{:x}", key.finalize()));
        fs::create_dir_all(&parent)?;
        let snapshot = parent.join("snapshot.json");
        let directory = tempfile::tempdir_in(&parent)?;
        let inputs = fingerprint(&root, &gradle_home)?;
        let mut cache = Self {
            root,
            gradle_home,
            snapshot,
            directory,
            inputs,
            restored: false,
        };
        if let Err(error) = cache.restore() {
            log::debug!("Kotlin workspace cache miss: {error:#}");
        }
        Ok(cache)
    }

    /// Expire resolved dependency metadata even when no local file exposes a changed version.
    fn restore(&mut self) -> Result<()> {
        let file = fs::File::open(&self.snapshot)?;
        ensure!(
            file.metadata()?.modified()?.elapsed()? < Duration::from_secs(86400),
            "expired snapshot"
        );
        let saved: Snapshot = serde_json::from_reader(io::BufReader::new(file))?;
        ensure!(
            saved.inputs == self.inputs
                && saved.library_state == library_state(&saved.model, self.directory.path())?,
            "changed inputs"
        );
        ensure!(
            saved.model["modules"]
                .as_array()
                .is_some_and(|m| !m.is_empty()),
            "empty workspace"
        );
        fs::write(
            self.directory.path().join("workspace.json"),
            serde_json::to_vec(&saved.model)?,
        )?;
        self.restored = true;
        Ok(())
    }

    /// Publish only after exportWorkspace has completed and the original input digest still matches.
    fn publish(&self) -> Result<()> {
        ensure!(
            fingerprint(&self.root, &self.gradle_home)? == self.inputs,
            "Gradle inputs changed during Kotlin import"
        );
        let model: Value = serde_json::from_reader(io::BufReader::new(fs::File::open(
            self.directory.path().join("workspace.json"),
        )?))?;
        let modules = model["modules"]
            .as_array()
            .context("missing Kotlin modules")?;
        ensure!(!modules.is_empty(), "empty Kotlin model");
        // External included builds can change without an event in this worktree.
        ensure!(
            modules
                .iter()
                .filter_map(|m| m["externalProjectPath"].as_str())
                .all(|p| exported_path(p, self.directory.path()).starts_with(&self.root)),
            "model includes external build roots"
        );
        let library_state = library_state(&model, self.directory.path())?;
        let mut file =
            NamedTempFile::new_in(self.snapshot.parent().context("missing cache directory")?)?;
        {
            let mut out = io::BufWriter::new(file.as_file_mut());
            serde_json::to_writer(
                &mut out,
                &Snapshot {
                    inputs: self.inputs.clone(),
                    library_state,
                    model,
                },
            )?;
            out.flush()?;
        }
        file.persist(&self.snapshot)?;
        log::info!("Saved Kotlin Gradle workspace for {}", self.root.display());
        Ok(())
    }
}

impl Session {
    /// The native importer reports the same progress title for JSON and Gradle.
    pub(super) fn restored(&self) -> bool {
        self.cache.restored
    }

    /// Adjust only the bundled single-root Gradle import after user initialization overrides
    /// are merged. Cache I/O errors fall back to the unmodified Gradle initialization.
    pub(super) async fn prepare(
        server: &LanguageServer,
        root: &Path,
        options: &mut Option<Value>,
        cx: &mut AsyncApp,
    ) -> Option<Self> {
        if server.name().0.as_ref() != "kotlin-lsp" {
            return None;
        }
        let bundle = paths::bundled_android_languages_dir()?;
        if server.binary().path != bundle.join("kotlin/bin/intellij-server") {
            return None;
        }
        let options = options.as_mut()?;
        let projects = options.get("projects")?.as_array()?;
        if projects.len() != 1
            || projects[0]["type"] != "gradle"
            || projects[0]["path"].as_str()?
                != crate::lsp_command::file_path_to_lsp_url(root)
                    .ok()?
                    .as_str()
        {
            return None;
        }
        let env = server.binary().env.as_ref()?;
        let home = env
            .get("GRADLE_USER_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join(".gradle"));
        let environment = env
            .iter()
            .filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "JAVA_HOME"
                        | "GRADLE_USER_HOME"
                        | "ANDROID_HOME"
                        | "ANDROID_SDK_ROOT"
                        | "GRADLE_OPTS"
                        | "JAVA_TOOL_OPTIONS"
                ) || k.starts_with("ORG_GRADLE_PROJECT_")
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let identity = json!([root, options, environment]);
        let root = root.to_path_buf();
        let cache = cx
            .background_spawn(async move { Cache::open(root, home, identity, bundle) })
            .await
            .log_err()?;
        if cache.restored {
            options["projects"] = json!([{"type": "json", "path": Uri::from_file_path(cache.directory.path()).ok()?.as_str()}]);
            log::info!(
                "Restoring Kotlin Gradle workspace for {}",
                cache.root.display()
            );
        }
        let (tx, events) = async_channel::unbounded();
        server
            .on_notification::<ImportState, _>(move |state, _| {
                let folder =
                    state["folders"]
                        .as_array()
                        .and_then(|folders| match folders.as_slice() {
                            [folder] => Some(folder),
                            _ => None,
                        });
                let event = match state["phase"].as_str() {
                    Some("FINISHED") => match folder {
                        Some(f) if f["status"] == "SUCCESS" && f["tool"] == "gradle" => {
                            ImportEvent::GradleReady
                        }
                        Some(f) if f["status"] == "SUCCESS" && f["tool"] == "json" => {
                            ImportEvent::JsonReady
                        }
                        _ => ImportEvent::Failed,
                    },
                    Some("FAILED") => ImportEvent::Failed,
                    _ => return,
                };
                tx.try_send(event).ok();
            })
            .detach();
        Some(Self {
            cache: Arc::new(cache),
            events,
        })
    }

    /// Re-enter the real Gradle importer if the JSON driver fails or its build inputs change.
    pub(super) fn observe(
        self,
        server: &Arc<LanguageServer>,
        tree: WeakEntity<Worktree>,
        store: WeakEntity<LspStore>,
        id: WorktreeId,
        cx: &AsyncApp,
    ) -> Task<()> {
        let server = Arc::downgrade(server);
        cx.spawn(async move |cx| {
            let cache = self.cache;
            let (changes, changed) = async_channel::bounded(1);
            let _watch = if cache.restored {
                tree.upgrade().map(|tree| {
                    cx.update(|cx| {
                        cx.subscribe(&tree, move |_, event, _| {
                            if let worktree::Event::UpdatedEntries(entries) = event
                                && entries.iter().any(|(p, _, change)| {
                                    *change != PathChange::Loaded
                                        && (model_input(p.as_std_path())
                                            || source_set_directory(p.as_std_path()))
                                })
                            {
                                changes.try_send(ImportEvent::InputsChanged).ok();
                            }
                        })
                    })
                })
            } else {
                None
            };
            loop {
                let event = if cache.restored && _watch.is_some() {
                    futures::future::select(Box::pin(self.events.recv()), Box::pin(changed.recv()))
                        .await
                        .factor_first()
                        .0
                } else {
                    self.events.recv().await
                };
                let Ok(event) = event else { break };
                match event {
                    ImportEvent::GradleReady if !cache.restored => {
                        let Some(server) = server.upgrade() else {
                            break;
                        };
                        let request = server.request::<lsp::request::ExecuteCommand>(
                            ExecuteCommandParams {
                                command: "exportWorkspace".into(),
                                arguments: vec![json!(cache.directory.path())],
                                ..Default::default()
                            },
                            Duration::from_secs(60),
                        );
                        drop(server);
                        if request.await.into_response().log_err().is_some() {
                            cx.background_spawn(async move { cache.publish() })
                                .await
                                .log_err();
                        }
                        break;
                    }
                    ImportEvent::Failed if cache.restored => {}
                    ImportEvent::InputsChanged | ImportEvent::JsonReady if cache.restored => {
                        let current = cache.clone();
                        if cx
                            .background_spawn(async move {
                                fingerprint(&current.root, &current.gradle_home)
                            })
                            .await
                            .log_err()
                            .as_ref()
                            == Some(&cache.inputs)
                        {
                            continue;
                        }
                    }
                    _ => continue,
                }
                let snapshot = cache.snapshot.clone();
                cx.background_spawn(async move {
                    match fs::remove_file(snapshot) {
                        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                        result => result,
                    }
                })
                .await
                .log_err();
                let Some(server) = server.upgrade() else {
                    break;
                };
                let server_id = server.server_id();
                let name = server.name();
                drop(server);
                store
                    .update(cx, |store, cx| {
                        let Some(local) = store.as_local() else {
                            return;
                        };
                        let language = local.languages.language_for_name("Kotlin");
                        let (_, stopped) = store.stop_local_language_servers_for_buffers(
                            &[],
                            [LanguageServerSelector::Id(server_id)]
                                .into_iter()
                                .collect(),
                            cx,
                        );
                        // Restored and Git-ignored buffers may have no source in the rebuilt LSP tree.
                        // Reuse the original Gradle root after shutdown, with the current server settings.
                        cx.spawn(async move |store, cx| {
                            stopped.await;
                            let Some(language) = language.await.log_err() else {
                                return;
                            };
                            store
                                .update(cx, |store, cx| {
                                    if let Some(local) = store.as_local_mut() {
                                        local.servers_for_source(
                                            ProjectPath {
                                                worktree_id: id,
                                                path: super::RelPath::empty().into(),
                                            },
                                            &language,
                                            [LanguageServerSelector::Name(name)]
                                                .into_iter()
                                                .collect(),
                                            LanguageServerStartMode::Automatic,
                                            cx,
                                        );
                                    }
                                })
                                .log_err();
                        })
                        .detach();
                    })
                    .log_err();
                break;
            }
        })
    }
}
