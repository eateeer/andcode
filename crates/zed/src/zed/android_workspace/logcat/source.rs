use std::{collections::HashMap, io, process::Stdio, sync::Arc};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::{Local, TimeZone as _};
use futures::io::{AsyncRead, AsyncReadExt as _, BufReader};
use smol::{channel::Sender, process::Command};

use super::super::run_controls::{adb, output};

#[derive(Clone)]
pub(super) struct Record {
    pub time: String,
    pub seconds: i64,
    pub nanos: u32,
    pub pid: u32,
    pub tid: u32,
    pub uid: Option<u32>,
    pub priority: u8,
    pub tag: String,
    pub message: String,
}

pub(super) const LEVELS: [&str; 6] = ["V", "D", "I", "W", "E", "F"];

#[derive(Default)]
pub(super) struct Names {
    packages: HashMap<u32, Vec<Arc<str>>>,
    processes: HashMap<u32, (u32, Arc<str>)>,
}

impl Names {
    pub fn resolve(&self, record: &Record) -> (Arc<str>, Arc<str>) {
        // A recycled PID must never associate old records with an unrelated app.
        let process = self
            .processes
            .get(&record.pid)
            .filter(|(uid, _)| record.uid.is_none_or(|original| original == *uid));
        let name = process.map(|(_, name)| name.clone()).unwrap_or_default();
        let package = record
            .uid
            .or_else(|| process.map(|(uid, _)| *uid))
            .and_then(|uid| self.packages.get(&uid))
            .and_then(|packages| {
                packages
                    .iter()
                    .find(|package| name.split(':').next() == Some(package.as_ref()))
                    .or_else(|| (packages.len() == 1).then(|| packages.first()).flatten())
            });
        (package.cloned().unwrap_or_default(), name)
    }
}

fn command(serial: &str) -> Command {
    let mut command = Command::new(adb());
    command.args(["-s", serial]).kill_on_drop(true);
    command
}

pub(super) async fn version(serial: &str) -> Result<String> {
    let version = output(
        command(serial).args([
            "shell",
            "getprop ro.build.version.release; getprop ro.build.version.sdk",
        ]),
        "Android version",
    )
    .await?;
    let mut lines = version.lines().map(str::trim);
    Ok(format!(
        "Android {}, API {}",
        lines.next().context("Missing Android version")?,
        lines.next().context("Missing Android API level")?
    ))
}

pub(super) async fn names(serial: &str) -> Result<Names> {
    let (packages, processes) = futures::try_join!(
        async {
            output(
                command(serial).args(["shell", "pm", "list", "packages", "-U"]),
                "Package lookup",
            )
            .await
        },
        async {
            output(
                command(serial).args(["shell", "ps", "-A", "-o", "UID,PID,NAME"]),
                "Process lookup",
            )
            .await
        }
    )?;
    let mut names = Names::default();
    for line in packages.lines() {
        if let Some((package, uid)) = line
            .trim()
            .strip_prefix("package:")
            .and_then(|line| line.rsplit_once(" uid:"))
            && let Ok(uid) = uid.parse()
        {
            names.packages.entry(uid).or_default().push(package.into());
        }
    }
    for line in processes.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(uid), Some(pid), Some(name)) = (fields.next(), fields.next(), fields.next())
            && let (Ok(pid), Ok(uid)) = (pid.parse(), uid.parse())
        {
            names.processes.insert(pid, (uid, name.into()));
        }
    }
    Ok(names)
}

pub(super) async fn stream(serial: &str, since: &str, sender: Sender<Record>) -> Result<()> {
    // Binary frames preserve UID, arbitrary message whitespace and multiline stack traces.
    let mut child = command(serial)
        .args([
            "exec-out", "logcat", "-B", "-b", "main", "-b", "system", "-b", "crash", "-T", since,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Starting ADB Logcat")?;
    let stdout = child.stdout.take().context("Missing ADB output")?;
    let mut stderr = child.stderr.take().context("Missing ADB error stream")?;
    let read = async {
        let mut reader = BufReader::new(stdout);
        while let Some(record) = read_record(&mut reader).await? {
            if sender.send(record).await.is_err() {
                return Ok(());
            }
        }
        anyhow::Ok(())
    };
    let mut error = String::new();
    futures::try_join!(read, async {
        stderr.read_to_string(&mut error).await?;
        anyhow::Ok(())
    })?;
    let status = child.status().await?;
    bail!("Logcat disconnected ({status}). {}", error.trim())
}

async fn read_record(reader: &mut (impl AsyncRead + Unpin)) -> Result<Option<Record>> {
    let mut prefix = [0; 4];
    if reader.read(&mut prefix[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut prefix[1..]).await?;
    let size = u16::from_le_bytes([prefix[0], prefix[1]]) as usize;
    let header_size = u16::from_le_bytes([prefix[2], prefix[3]]) as usize;
    let header_size = if header_size == 0 { 20 } else { header_size };
    ensure!(
        (20..=128).contains(&header_size),
        "Invalid Logcat frame header ({header_size})"
    );
    let mut header = [0; 124];
    reader.read_exact(&mut header[..header_size - 4]).await?;
    let mut payload = vec![0; size];
    reader.read_exact(&mut payload).await?;
    let word = |offset: usize| u32::from_le_bytes(std::array::from_fn(|i| header[offset + i]));
    let seconds = i64::from(word(8));
    let time = Local
        .timestamp_opt(seconds, word(12))
        .single()
        .context("Invalid Logcat timestamp")?;
    let (&priority, text) = payload.split_first().context("Empty Logcat frame")?;
    let split = text
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Unterminated Logcat tag"))?;
    Ok(Some(Record {
        time: time.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        seconds,
        nanos: word(12),
        pid: word(0),
        tid: word(4),
        uid: (header_size >= 28).then(|| word(20)),
        priority: priority.clamp(2, 7) - 2,
        tag: String::from_utf8_lossy(&text[..split]).into_owned(),
        message: String::from_utf8_lossy(
            text[split + 1..]
                .strip_suffix(&[0])
                .unwrap_or(&text[split + 1..]),
        )
        .trim_end_matches('\n')
        .to_string(),
    }))
}

pub(super) enum Link {
    Url(String),
    Frame {
        file: String,
        package: String,
        row: u32,
    },
}

pub(super) fn links(message: &str) -> Vec<(std::ops::Range<usize>, Link)> {
    let mut links: Vec<_> = linkify::LinkFinder::new()
        .links(message)
        .filter(|link| {
            link.as_str().starts_with("https://") || link.as_str().starts_with("http://")
        })
        .map(|link| {
            (
                link.start()..link.end(),
                Link::Url(link.as_str().to_owned()),
            )
        })
        .collect();
    let mut offset = 0;
    for line in message.split_inclusive('\n') {
        if let Some((method, location)) = line
            .trim()
            .strip_prefix("at ")
            .and_then(|frame| frame.strip_suffix(')'))
            .and_then(|frame| frame.rsplit_once('('))
            && let Some((file, number)) = location.rsplit_once(':')
            && (file.ends_with(".kt") || file.ends_with(".java"))
            && let Ok(number) = number.parse::<u32>()
            && let Some(row) = number.checked_sub(1)
            && let Some(package) = method.rsplitn(3, '.').nth(2)
            && let Some(start) = line.rfind(location)
        {
            let start = offset + start;
            links.push((
                start..start + location.len(),
                Link::Frame {
                    file: file.into(),
                    package: package.replace('.', "/"),
                    row,
                },
            ));
        }
        offset += line.len();
    }
    links.sort_by_key(|(range, _)| range.start);
    links
}
