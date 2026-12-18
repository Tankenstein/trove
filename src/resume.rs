use std::path::Path;
use std::process::{Command, ExitCode};

use anyhow::Result;

use crate::display::{printable, tilde};
use crate::env::Env;
use crate::search::Session;
use crate::shell::{self, Quoting, quote};

pub fn command(s: &Session, q: Quoting) -> String {
    let words: Vec<String> = s
        .agent
        .resume(&s.sid, &s.file)
        .iter()
        .map(|w| quote(w, q))
        .collect();
    if Path::new(&s.cwd).is_absolute() {
        format!("cd {} && {}", quote(&s.cwd, q), words.join(" "))
    } else {
        words.join(" ")
    }
}

pub fn resume(s: &Session, env: &Env) -> Result<ExitCode> {
    let cmd = command(s, Quoting::of(env));
    let cwd = Path::new(&s.cwd);
    if !cwd.is_absolute() || !cwd.is_dir() {
        eprintln!(
            "trove: this chat's folder no longer exists. To resume it anyway:\n  {}",
            printable(&cmd)
        );
        return Ok(ExitCode::FAILURE);
    }
    shell::sync(env);
    // Under the shell hook, the shell runs the command itself, so it stays in the chat's folder.
    if let Some(file) = env.var("TROVE_CMD_FILE") {
        std::fs::write(file, &cmd)?;
        return Ok(ExitCode::SUCCESS);
    }
    shell::offer(env);

    let words = s.agent.resume(&s.sid, &s.file);
    let (bin, args) = words.split_first().expect("a resume command has a program");
    eprintln!(
        "\x1b[2mcd {} && {}\x1b[0m",
        printable(&tilde(&s.cwd, env.home_str())),
        printable(&words.join(" "))
    );
    let mut child = Command::new(bin);
    // Shells and wrapper scripts trust $PWD over the real working directory.
    child.args(args).current_dir(&s.cwd).env("PWD", &s.cwd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = child.exec();
        anyhow::bail!("couldn't start {bin}: {err}");
    }
    #[cfg(not(unix))]
    {
        let status = child
            .status()
            .map_err(|e| anyhow::anyhow!("couldn't start {bin}: {e}"))?;
        let code = status.code().map_or(1, |c| {
            if c == 0 {
                0
            } else {
                u8::try_from(c).unwrap_or(1).max(1)
            }
        });
        Ok(ExitCode::from(code))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::agents::Agent;
    use crate::agents::claude::Claude;
    use crate::agents::codex::Codex;

    fn session(agent: &'static dyn Agent, cwd: &str) -> Session {
        Session {
            id: 1,
            agent,
            sid: "7c6b5a49-3827-4165-8e0d-9f8a7b6c5d4e".into(),
            cwd: cwd.into(),
            file: PathBuf::new(),
            title: String::new(),
            last_prompt: String::new(),
            model: String::new(),
            messages: 1,
            started: 0,
            updated: 0,
            archived: false,
        }
    }

    #[test]
    fn commands() {
        let (plain, spaced) = if cfg!(windows) {
            (r"C:\Users\a\shop", r"C:\Users\a\my shop")
        } else {
            ("/Users/a/shop", "/Users/a/my shop")
        };
        assert_eq!(
            command(&session(&Claude, plain), Quoting::Posix),
            format!(
                "cd {} && claude --resume 7c6b5a49-3827-4165-8e0d-9f8a7b6c5d4e",
                quote(plain, Quoting::Posix)
            )
        );
        assert_eq!(
            command(&session(&Codex, spaced), Quoting::Posix),
            format!(
                "cd {} && codex resume 7c6b5a49-3827-4165-8e0d-9f8a7b6c5d4e",
                quote(spaced, Quoting::Posix)
            )
        );
        // Non-absolute / option-like cwd values never emit `cd -` or `cd -P`.
        for bad in ["", "-", "-P", "relative/dir"] {
            assert_eq!(
                command(&session(&Claude, bad), Quoting::Posix),
                "claude --resume 7c6b5a49-3827-4165-8e0d-9f8a7b6c5d4e"
            );
        }
    }
}
