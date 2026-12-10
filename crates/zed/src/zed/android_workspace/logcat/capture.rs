use std::{path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context as _, Result, ensure};
use futures::{AsyncWriteExt as _, FutureExt as _, pin_mut, select};
use smol::{channel::Receiver, process::Command};

use super::super::run_controls::adb;

// Keep the recording on the device until screenrecord finalizes the MP4 index.
// The remote shell owns its unique temporary file, including cleanup on disconnect.
const RECORD: &str = r#"
file=$(mktemp /data/local/tmp/zedroid-logcat.XXXXXXXX) || exit 1
trap 'rm -f "$file"' EXIT
screenrecord "$file" </dev/null >&2 &
recorder=$!
trap 'kill -INT "$recorder" 2>/dev/null; exit 1' HUP TERM
read -r stop
kill -INT "$recorder" 2>/dev/null
wait "$recorder" || exit 1
cat "$file"
"#;

pub(super) async fn save(serial: String, path: PathBuf, stop: Option<Receiver<()>>) -> Result<()> {
    let file = tempfile::NamedTempFile::new_in(path.parent().context("Missing output directory")?)?;
    let mut command = Command::new(adb());
    command.args(["-s", &serial]).kill_on_drop(true);
    if stop.is_some() {
        command.args(["shell", "-T", RECORD]).stdin(Stdio::piped());
    } else {
        command.args(["exec-out", "screencap", "-p"]);
    }
    let mut child = command
        .stdout(file.reopen()?)
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take();
    let wait = child.output().fuse();
    pin_mut!(wait);
    let output = if let (Some(stop), Some(input)) = (stop, input.as_mut()) {
        let finish = smol::future::race(
            async {
                stop.recv().await.ok();
            },
            async {
                smol::Timer::after(Duration::from_secs(175)).await;
            },
        )
        .fuse();
        pin_mut!(finish);
        select! {
            result = wait => result?,
            () = finish => {
                // The device may have finished recording just before Stop was clicked.
                match input.write_all(b"\n").await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                    Err(error) => return Err(error.into()),
                }
                wait.await?
            }
        }
    } else {
        wait.await?
    };
    ensure!(
        output.status.success() && file.as_file().metadata()?.len() > 0,
        "Device capture failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    file.persist(&path)
        .with_context(|| format!("Saving {}", path.display()))?;
    Ok(())
}
