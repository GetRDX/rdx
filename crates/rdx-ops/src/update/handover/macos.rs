//! Starting the move in this account's Aqua session on macOS.
//!
//! Where this process runs in that session, the move is started apart from it, as an update a
//! host hands over starts its updater. Elsewhere (over SSH, whose processes launchd keeps in
//! the account's Background session) it is a job loaded into the account's own GUI domain
//! (`launchctl bootstrap gui/<uid>`), which launchd runs in the Aqua session; an account that
//! is not signed in at the screen has no such domain to load it into. The job runs once, from
//! a property list in this account's private runtime directory, and is removed with that file
//! once the move reported back. Its processes are its own group, so removing the job ends
//! nothing that the move started.
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const LAUNCHCTL: &str = "/bin/launchctl";

/// Why the move was not started.
pub enum Unstarted {
    /// This account has no Aqua session to start it in.
    NoDesktop,
    Failed,
}

/// A move that was started, and what is left of how it was started.
pub enum Started {
    Apart,
    Job { label: String, file: PathBuf },
}

impl Started {
    /// Removes the job the move ran as, once it has ended.
    pub fn remove(self) {
        if let Self::Job { label, file } = self {
            let _ = launchctl(&["bootout", &format!("{}/{label}", domain())]);
            let _ = fs::remove_file(file);
        }
    }
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn launchctl(args: &[&str]) -> io::Result<String> {
    let output = Command::new(LAUNCHCTL)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("launchctl refused"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Starts `program` with `args` in this account's Aqua session. `requested` names its job.
pub fn start(program: &Path, args: &[&str], requested: u64) -> Result<Started, Unstarted> {
    if launchctl(&["managername"]).is_ok_and(|manager| manager == "Aqua") {
        return super::remote::start_apart(program, args)
            .map(|()| Started::Apart)
            .map_err(|_| Unstarted::Failed);
    }
    if launchctl(&["print", &domain()]).is_err() {
        return Err(Unstarted::NoDesktop);
    }
    let label = format!(
        "dev.panicisreal.rdx.update.{}.move-host.{requested}",
        rdx_control::CHANNEL
    );
    let file = rdx_control::runtime_dir()
        .map_err(|_| Unstarted::Failed)?
        .join(format!("{label}.plist"));
    let mut words = vec![program.to_str().ok_or(Unstarted::Failed)?];
    words.extend_from_slice(args);
    write_job(&file, &label, &words).map_err(|_| Unstarted::Failed)?;
    let file_text = file.to_str().ok_or(Unstarted::Failed)?;
    if launchctl(&["bootstrap", &domain(), file_text]).is_err() {
        let _ = fs::remove_file(&file);
        return Err(Unstarted::Failed);
    }
    Ok(Started::Job { label, file })
}

/// Writes the property list of a job that runs `words` once, as soon as it is loaded.
fn write_job(file: &Path, label: &str, words: &[&str]) -> io::Result<()> {
    let mut text = String::from(concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        "\n",
        r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">"#,
        "\n<plist version=\"1.0\"><dict>",
    ));
    text.push_str(&format!(
        "<key>Label</key><string>{}</string>",
        escape(label)
    ));
    text.push_str("<key>ProgramArguments</key><array>");
    for word in words {
        text.push_str(&format!("<string>{}</string>", escape(word)));
    }
    text.push_str("</array><key>RunAtLoad</key><true/><key>AbandonProcessGroup</key><true/>");
    text.push_str("<key>LimitLoadToSessionType</key><string>Aqua</string>");
    text.push_str("</dict></plist>\n");
    let _ = fs::remove_file(file);
    let mut written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)?;
    written.write_all(text.as_bytes())?;
    written.sync_all()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Only a Windows host runs with administrator rights.
pub fn earlier_runs_elevated() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The job runs exactly the move's words, once, in the Aqua session, and its processes
    /// outlive its removal; a path with markup in it is written as text.
    #[test]
    fn the_job_runs_the_moves_words_once_in_the_aqua_session() {
        let folder = std::env::temp_dir().join(format!("rdx-move-job-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("job.plist");
        write_job(
            &file,
            "a.b",
            &["/opt/a&b/rdx", "update", "--move-host", "7"],
        )
        .unwrap();
        let text = fs::read_to_string(&file).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        assert!(
            text.contains("<key>Label</key><string>a.b</string>"),
            "{text}"
        );
        assert!(text.contains(
            "<array><string>/opt/a&amp;b/rdx</string><string>update</string><string>--move-host</string><string>7</string></array>"
        ), "{text}");
        assert!(text.contains("<key>RunAtLoad</key><true/>"), "{text}");
        assert!(
            text.contains("<key>AbandonProcessGroup</key><true/>"),
            "{text}"
        );
        assert!(text.contains("<string>Aqua</string>"), "{text}");
        assert!(!text.contains("KeepAlive"), "{text}");
    }
}
