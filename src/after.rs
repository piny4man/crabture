//! The after-save command: `after=` in the preferences file runs once a
//! capture is saved, with `{file}` standing for the saved file.  A URL it
//! prints goes to the clipboard in place of the image.
//!
//! The command runs in a detached `crabture --__after-save <file>` process,
//! spawned once the clipboard and the file are done, so it adds nothing to
//! closing the overlay.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the command may run before it is stopped.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// What the command did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It succeeded and printed this URL.
    Url(String),
    /// It succeeded without printing a URL.
    Done,
    /// It exited unsuccessfully, or could not start; the reason to show.
    Failed(String),
    /// It was still running after the timeout, and was stopped.
    TimedOut,
}

/// `template` with every `{file}` replaced by `file`, quoted for `sh`.
pub fn command_line(template: &str, file: &Path) -> String {
    template.replace("{file}", &shell_quote(&file.to_string_lossy()))
}

/// `s` as one `sh` word: single-quoted, with each `'` written as `'\''`.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The first `http://` or `https://` URL in `output`.
pub fn find_url(output: &str) -> Option<&str> {
    output.match_indices("http").find_map(|(start, _)| {
        let rest = &output[start..];
        let host = rest
            .strip_prefix("https://")
            .or_else(|| rest.strip_prefix("http://"))?;
        let scheme = rest.len() - host.len();
        let end = rest
            .find(|c: char| c.is_whitespace() || "\"'<>`{}|\\^".contains(c))
            .unwrap_or(rest.len());
        let url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
        (url.len() > scheme).then_some(url)
    })
}

/// Run `command` with `sh -c`, stopping it (and whatever it started) after
/// `timeout`.
pub fn run(command: &str, timeout: Duration) -> Outcome {
    let deadline = Instant::now() + timeout;
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so a timeout stops what it started too.
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => return Outcome::Failed(format!("could not start: {err}")),
    };
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let group = rustix::process::Pid::from_child(&child);
                rustix::process::kill_process_group(group, rustix::process::Signal::KILL).ok();
                child.kill().ok();
                child.wait().ok();
                return Outcome::TimedOut;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(err) => return Outcome::Failed(format!("could not wait for it: {err}")),
        }
    };

    // Something it left running may keep the pipes open: wait for the
    // output no longer than the timeout allows.
    let left = deadline.saturating_duration_since(Instant::now());
    let stdout = stdout.recv_timeout(left).unwrap_or_default();
    if !status.success() {
        let stderr = stderr
            .recv_timeout(Duration::from_millis(100))
            .unwrap_or_default();
        return Outcome::Failed(failure_reason(&stderr, status));
    }
    match find_url(&stdout) {
        Some(url) => Outcome::Url(url.to_owned()),
        None => Outcome::Done,
    }
}

/// Everything `pipe` gives until it closes, read on its own thread.
fn read_all(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).ok();
            sender
                .send(String::from_utf8_lossy(&bytes).into_owned())
                .ok();
        });
    }
    receiver
}

/// The first line of the error output, or the exit code without one.
fn failure_reason(stderr: &str, status: ExitStatus) -> String {
    if let Some(line) = stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
        return line.chars().take(200).collect();
    }
    match status.code() {
        Some(code) => format!("exited with code {code}"),
        None => "stopped by a signal".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_file_placeholder_becomes_one_quoted_shell_word() {
        let file = PathBuf::from("/home/me/Pictures/my shot's \"best\".png");
        let line = command_line("upload {file} && echo {file}", &file);
        assert_eq!(
            line,
            r#"upload '/home/me/Pictures/my shot'\''s "best".png' && echo '/home/me/Pictures/my shot'\''s "best".png'"#
        );
    }

    #[test]
    fn a_quoted_path_reaches_the_command_unchanged() {
        let file = PathBuf::from("/tmp/a b'c\"d $HOME `x`.png");
        let line = command_line("printf %s {file}", &file);
        let out = Command::new("sh").arg("-c").arg(&line).output().unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            file.to_str().unwrap()
        );
    }

    #[test]
    fn a_template_without_the_placeholder_is_kept_as_written() {
        assert_eq!(
            command_line("notify-send hi", Path::new("/x.png")),
            "notify-send hi"
        );
    }

    #[test]
    fn a_printed_url_is_found_alone_in_json_or_in_a_sentence() {
        assert_eq!(
            find_url("https://0x0.st/abc.png\n"),
            Some("https://0x0.st/abc.png")
        );
        assert_eq!(
            find_url(r#"{"ok":true,"url":"https://i.example.com/x.png"}"#),
            Some("https://i.example.com/x.png")
        );
        assert_eq!(
            find_url("Uploaded to <http://host:8080/a?b=c> and done"),
            Some("http://host:8080/a?b=c")
        );
        assert_eq!(
            find_url("first https://a.example then https://b.example"),
            Some("https://a.example")
        );
    }

    #[test]
    fn output_without_a_url_has_none() {
        assert_eq!(find_url(""), None);
        assert_eq!(find_url("saved ok\n"), None);
        assert_eq!(find_url("https://"), None);
        assert_eq!(find_url("see ftp://host/file"), None);
    }

    #[test]
    fn a_command_that_prints_a_url_gives_the_url() {
        assert_eq!(
            run("echo uploading; echo https://example.com/s.png", TIMEOUT),
            Outcome::Url("https://example.com/s.png".into())
        );
    }

    #[test]
    fn a_quiet_successful_command_is_done() {
        assert_eq!(run("true", TIMEOUT), Outcome::Done);
    }

    #[test]
    fn a_failing_command_reports_its_error_output() {
        let Outcome::Failed(reason) = run("echo 'no network' >&2; exit 3", TIMEOUT) else {
            panic!("expected a failure");
        };
        assert!(reason.contains("no network"), "{reason}");
    }

    #[test]
    fn a_silent_failure_reports_its_exit_code() {
        let Outcome::Failed(reason) = run("exit 7", TIMEOUT) else {
            panic!("expected a failure");
        };
        assert!(reason.contains('7'), "{reason}");
    }

    #[test]
    fn a_command_past_the_timeout_is_stopped_with_its_children() {
        let started = Instant::now();
        let outcome = run(
            "sleep 5 & sleep 5; echo https://late.example",
            Duration::from_millis(200),
        );
        assert_eq!(outcome, Outcome::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}
