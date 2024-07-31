use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::trace;

use crate::{Error, Prompter, Result, Source};

pub struct RofiPrompter;

impl Prompter for RofiPrompter {
    async fn prompt_radio(
        &self,
        prompt: &str,
        description: &str,
        source: &[Source],
    ) -> Result<bool> {
        trace!("rofi radio");
        let mut cmd = Command::new("rofi");
        let mesg = if source.is_empty() {
            description.to_owned()
        } else {
            let mut out = format!("{description}\n\n<b>Requested on ",);
            for s in source.iter() {
                out.push_str(&s.to_string());
            }
            out.push_str("</b>");
            out
        };
        cmd.args([
            "-dmenu",
            "-mesg",
            &mesg,
            "-sync",
            "-only-match",
            "-p",
            prompt,
        ]);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::InputError(format!("failed to spawn rofi: {e}")))?;

        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(b"Yes\nNo\n")
            .await
            .map_err(|e| Error::InputError(format!("failed to write rofi variants: {e}")))?;

        let out = child
            .wait_with_output()
            .await
            .map_err(|e| Error::InputError(format!("failed to wait for rofi: {e}")))?;
        let stdout = out
            .stdout
            .strip_suffix(b"\n")
            .unwrap_or(&out.stdout)
            .to_owned();

        if &stdout == b"Yes" {
            Ok(true)
        } else if &stdout == b"No" {
            Ok(false)
        } else {
            Err(Error::InputError("bad rofi response".to_owned()))
        }
    }

    async fn prompt_text(
        &self,
        echo: bool,
        prompt: &str,
        description: &str,
        source: &[Source],
    ) -> Result<String> {
        trace!("rofi text");
        let mut cmd = Command::new("rofi");
        let mesg = if source.is_empty() {
            description.to_owned()
        } else {
            let mut out = format!("{description}\n\n<b>Requested on ",);
            for s in source.iter() {
                out.push_str(&s.to_string());
            }
            out.push_str("</b>");
            out
        };
        cmd.args(["-dmenu", "-mesg", &mesg, "-p", prompt]);
        if !echo {
            cmd.arg("-password");
        }
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| Error::InputError(format!("failed to spawn rofi: {e}")))?;

        let out = child
            .wait_with_output()
            .await
            .map_err(|e| Error::InputError(format!("failed to wait for rofi: {e}")))?;
        let stdout = out
            .stdout
            .strip_suffix(b"\n")
            .unwrap_or(&out.stdout)
            .to_owned();

        Ok(String::from_utf8_lossy(&stdout).to_string())
    }

    async fn display_text(&self, error: bool, description: &str, source: &[Source]) -> Result<()> {
        trace!("rofi display");
        let mut cmd = Command::new("rofi");
        let mut mesg = if source.is_empty() {
            description.to_owned()
        } else {
            let mut out = format!("{description}\n\n<b>Coming from ",);
            for s in source.iter() {
                out.push_str(&s.to_string());
            }
            out.push_str("</b>");
            out
        };
        if error {
            mesg.insert_str(0, "<span color=\"red\">");
            mesg.push_str("</span>");
        }
        cmd.args(["-e", &mesg, "-markup"]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::InputError(format!("failed to spawn rofi: {e}")))?;

        child
            .wait()
            .await
            .map_err(|e| Error::InputError(format!("failed to wait for rofi: {e}")))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use crate::rofi::RofiPrompter;
    use crate::{PrependSourcePrompter, Prompter as _, Source};

    #[tokio::test]
    async fn test() {
        let prompter = PrependSourcePrompter {
            prompter: RofiPrompter,
            source: vec![Source(Cow::Borrowed("ssh"))],
        };
        prompter
            .prompt_radio("Enable", "Polkit needs access", &[])
            .await
            .expect("rofi");
        prompter
            .prompt_text(false, "Password", "Polkit needs access", &[])
            .await
            .expect("rofi");
        prompter
            .display_text(true, "Polkit needs access", &[])
            .await
            .expect("rofi");
    }
}
