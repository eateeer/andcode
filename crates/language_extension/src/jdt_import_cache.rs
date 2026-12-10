use anyhow::{Context as _, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Buildship compares its saved model's timestamp with root scripts. Check contents first so
/// touching a script is cheap and changes to a known subproject also invalidate the model.
pub(crate) fn prepare(root: &Path, workspace: &Path, manifest: &Path) -> Result<()> {
    let preferences =
        workspace.join(".metadata/.plugins/org.eclipse.buildship.core/project-preferences");
    let entries = match fs::read_dir(&preferences) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let snapshot = cached_inputs(root, manifest).unwrap_or_else(|error| {
        log::debug!("Cannot reuse Gradle import inputs: {error:#}");
        None
    });
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let saved = entry.metadata()?.modified()?;
        // A model older than the successful Gradle invocation may belong to an interrupted import.
        let timestamp = match snapshot {
            Some((recorded, latest_script)) if saved >= recorded => saved.max(latest_script),
            _ => SystemTime::UNIX_EPOCH,
        };
        if timestamp != saved {
            fs::File::open(entry.path())?.set_modified(timestamp)?;
        }
    }
    Ok(())
}

/// Compare the build's recorded inputs, including paths that did not exist when Gradle ran.
fn cached_inputs(root: &Path, manifest: &Path) -> Result<Option<(SystemTime, SystemTime)>> {
    let file = fs::File::open(manifest)?;
    let recorded = file.metadata()?.modified()?;
    let inputs: BTreeMap<PathBuf, Option<String>> = serde_json::from_reader(file)?;
    anyhow::ensure!(
        ["settings.gradle", "settings.gradle.kts"]
            .iter()
            .all(|name| inputs.contains_key(&root.join(name))),
        "Gradle input snapshot belongs to a different root or is incomplete"
    );
    let mut latest_script = SystemTime::UNIX_EPOCH;
    // A new convention plugin or version catalog has no entry in the previous manifest.
    let entries = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| {
            !entry.file_type().is_dir()
                || !matches!(
                    entry.file_name().to_str(),
                    Some(".git" | ".gradle" | "build" | "node_modules")
                )
        });
    for entry in entries {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        let script = name.ends_with(".gradle") || name.ends_with(".gradle.kts");
        if entry.depth() == 1 && script {
            latest_script = latest_script.max(fs::metadata(entry.path())?.modified()?);
        }
        let relative = entry.path().strip_prefix(root)?;
        let build_logic = relative
            .ancestors()
            .any(|path| path.ends_with("buildSrc/src") || path.ends_with("build-logic/src"));
        if (build_logic
            || script
            || name.ends_with(".toml")
            || matches!(
                name.as_ref(),
                "gradle.lockfile" | "gradle.properties" | "gradle-wrapper.properties"
            ))
            && !inputs.contains_key(entry.path())
        {
            return Ok(None);
        }
    }
    for (path, expected) in inputs {
        let actual = match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {
                let mut digest = Sha256::new();
                std::io::copy(&mut fs::File::open(&path)?, &mut digest)?;
                Some(format!("{:x}", digest.finalize()))
            }
            Ok(_) => None,
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error).with_context(|| path.display().to_string()),
        };
        if actual != expected {
            return Ok(None);
        }
    }
    Ok(Some((recorded, latest_script)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A touched settings file must reuse a persisted model, while a nested configuration
    /// edit must invalidate it even if the root settings file did not change.
    #[test]
    fn compares_model_inputs_by_content() -> Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        let workspace = tempfile::tempdir()?;
        let manifest = workspace.path().join("inputs.json");
        let prefs = workspace
            .path()
            .join(".metadata/.plugins/org.eclipse.buildship.core/project-preferences");
        fs::create_dir_all(&prefs)?;
        fs::create_dir(root.join("app"))?;
        let settings = root.join("settings.gradle");
        let module = root.join("app/build.gradle");
        fs::write(&settings, "include ':app'")?;
        fs::write(&module, "")?;
        let inputs = BTreeMap::from([
            (
                settings.clone(),
                Some(format!("{:x}", Sha256::digest(fs::read(&settings)?))),
            ),
            (root.join("settings.gradle.kts"), None),
            (module.clone(), Some(format!("{:x}", Sha256::digest(b"")))),
        ]);
        fs::write(&manifest, serde_json::to_vec(&inputs)?)?;
        let pref = prefs.join("root");
        fs::write(&pref, "saved model")?;
        let touched = SystemTime::now() + Duration::from_secs(5);
        fs::File::open(&settings)?.set_modified(touched)?;
        prepare(root, workspace.path(), &manifest)?;
        assert_eq!(
            fs::metadata(&pref)?.modified()?,
            fs::metadata(settings)?.modified()?
        );

        fs::write(module, "dependencies { implementation project(':lib') }")?;
        prepare(root, workspace.path(), &manifest)?;
        assert_eq!(fs::metadata(pref)?.modified()?, SystemTime::UNIX_EPOCH);
        Ok(())
    }
}
