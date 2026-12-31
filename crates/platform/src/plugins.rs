//! Plugins as external processes: streaming JSON lines or periodic oneshot commands,
//! always bound to a Windows Job Object so nothing outlives Smooth.
use crate::util::thread;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Result, Seek, SeekFrom, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

/// Maximum bytes accepted for a single JSON line.
const LINE: u64 = 256 << 10;
/// Minimum pause between consecutive streaming updates so a noisy plugin cannot starve the bar.
const PAUSE: Duration = Duration::from_millis(100);
/// Per-plugin stderr log next to `plugin.toml`, truncated on each start.
const ERRORS: &str = "errors.txt";

pub enum Event {
    Line(String),
    /// The plugin ended or failed to run; carries the last stderr line or spawn error.
    End(String),
}

enum Control {
    Click(String),
    Stop,
}

/// Handle to a running plugin; dropping it terminates the process tree via its Job Object.
pub struct Plugin {
    tx: Sender<Control>,
    _job: Arc<OwnedHandle>,
}

impl Plugin {
    pub fn send(&self, payload: String) {
        let _ = self.tx.send(Control::Click(payload));
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.tx.send(Control::Stop);
    }
}

/// Start a plugin. If `interval_secs == 0`, runs as a persistent streaming process;
/// otherwise executes `command` immediately and every `interval_secs` seconds.
pub fn start(dir: PathBuf, command: Vec<String>, interval_secs: u64, merged: bool, post: impl Fn(Event) + Send + 'static) -> Result<Plugin> {
    let (tx, rx) = channel::<Control>();
    let job = Arc::new(job()?);
    let theirs = job.clone();
    if interval_secs == 0 {
        thread("plugin", move || run_streaming(dir, command, merged, theirs, rx, post));
    } else {
        let period = Duration::from_secs(interval_secs.max(1));
        thread("plugin poll", move || run_interval(dir, command, period, merged, theirs, rx, post));
    }
    Ok(Plugin { tx, _job: job })
}

fn run_streaming(dir: PathBuf, command: Vec<String>, merged: bool, job: Arc<OwnedHandle>, rx: Receiver<Control>, post: impl Fn(Event) + Send + 'static) {
    let (mut input, output) = match spawn_streaming(&dir, &command, merged, &job) {
        Ok(x) => x,
        Err(e) => return post(Event::End(e.to_string())),
    };
    thread("plugin input", move || {
        while let Ok(Control::Click(line)) = rx.recv() {
            if input.write_all(line.as_bytes()).is_err() || input.flush().is_err() {
                break;
            }
        }
    });
    let mut output = BufReader::new(output);
    let mut buf = vec![];
    while (&mut output).take(LINE).read_until(b'\n', &mut buf).is_ok_and(|n| n > 0 && (n as u64) < LINE) {
        post(Event::Line(String::from_utf8_lossy(&buf).into_owned()));
        buf.clear();
        std::thread::sleep(PAUSE);
    }
    post(Event::End(last_words(&dir.join(ERRORS)).unwrap_or_default()));
}

fn run_interval(dir: PathBuf, command: Vec<String>, period: Duration, merged: bool, job: Arc<OwnedHandle>, rx: Receiver<Control>, post: impl Fn(Event) + Send + 'static) {
    let mut click_id: Option<String> = None;
    loop {
        match run_once(&dir, &command, merged, &job, click_id.as_deref()) {
            Ok(Some(line)) => post(Event::Line(line)),
            Ok(None) => {}
            Err(e) => post(Event::End(e)),
        }
        match rx.recv_timeout(period) {
            Ok(Control::Click(id)) => click_id = Some(id),
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => click_id = None,
        }
    }
}

fn run_once(dir: &Path, command: &[String], merged: bool, job: &Arc<OwnedHandle>, click_id: Option<&str>) -> std::result::Result<Option<String>, String> {
    let mut child = spawn_child(dir, command, merged, job, Stdio::null(), click_id).map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().unwrap();
    let mut buf = vec![];
    let _ = stdout.take(LINE).read_to_end(&mut buf);
    let status = child.wait().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    if let Some(line) = text.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        return Ok(Some(line.to_string()));
    }
    if !status.success() {
        return Err(last_words(&dir.join(ERRORS)).unwrap_or_else(|_| format!("exit {status}")));
    }
    Ok(None)
}

fn spawn_streaming(dir: &Path, command: &[String], merged: bool, job: &Arc<OwnedHandle>) -> Result<(ChildStdin, ChildStdout)> {
    let mut child = spawn_child(dir, command, merged, job, Stdio::piped(), None)?;
    Ok((child.stdin.take().unwrap(), child.stdout.take().unwrap()))
}

fn spawn_child(dir: &Path, command: &[String], merged: bool, job: &Arc<OwnedHandle>, stdin: Stdio, click_id: Option<&str>) -> Result<Child> {
    let (name, args) = command.split_first().ok_or(std::io::ErrorKind::InvalidInput)?;
    let own = dir.join(name);
    let mut cmd = Command::new(if own.is_file() { own } else { name.into() });
    cmd.args(args)
        .current_dir(dir)
        .env("SMOOTH_MERGED", if merged { "1" } else { "0" })
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(File::create(dir.join(ERRORS)).map_or(Stdio::null(), Into::into))
        .creation_flags(CREATE_NO_WINDOW.0);
    if let Some(id) = click_id {
        cmd.env("SMOOTH_CLICK", id);
    }
    let mut child = cmd.spawn()?;
    if let Err(e) = unsafe { AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle())) } {
        let _ = child.kill();
        return Err(e.into());
    }
    Ok(child)
}

/// Windows ends every process in the job as soon as the last handle closes — even on `taskkill /F`.
fn job() -> Result<OwnedHandle> {
    unsafe {
        let job = CreateJobObjectW(None, None)?;
        let owned = OwnedHandle::from_raw_handle(job.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits as *const _ as _, size_of_val(&limits) as u32)?;
        Ok(owned)
    }
}

fn last_words(errors: &Path) -> Result<String> {
    let mut f = File::open(errors)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096)))?;
    let mut b = vec![];
    f.read_to_end(&mut b)?;
    Ok(String::from_utf8_lossy(&b).lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").chars().take(160).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn streams_lines_and_ends_cleanly() {
        let dir = std::env::temp_dir().join(format!("smooth-plugin-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (tx, rx) = channel();
        let _p = start(dir.clone(), vec!["cmd".into(), "/C".into(), "echo".into(), "hello-stream".into()], 0, false, move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(first, Event::Line(l) if l.trim() == "hello-stream"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn polls_periodically_with_interval() {
        let dir = std::env::temp_dir().join(format!("smooth-plugin-poll-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (tx, rx) = channel();
        let p = start(dir.clone(), vec!["cmd".into(), "/C".into(), "echo".into(), "hello-poll".into()], 60, false, move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(first, Event::Line(l) if l.trim() == "hello-poll"));
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
