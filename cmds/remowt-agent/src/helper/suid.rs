use std::pin::pin;
use std::process::Stdio;

use anyhow::{bail, anyhow};
use futures::stream::Peekable;
use futures::StreamExt as _;
use nix::unistd::User;
use polkit_shared::Identity;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::select;
use tokio_util::codec::{FramedRead, LinesCodec};
use ui_prompt::Prompter;

use super::Helper;

#[derive(Clone)]
pub struct SuidHelper;
impl Helper for SuidHelper {
    async fn help_me<P: Prompter + 'static>(
        &self,
        cookie: &str,
        prompt: P,
        identity: Identity,
    ) -> anyhow::Result<()> {
        let Some(uid) = dbg!(identity.uid()) else {
            bail!("can't process identity");
        };
        let user = User::from_uid(dbg!(uid))
            .map_err(|e| anyhow!("error querying user: {e}"))?
            .ok_or_else(|| anyhow!("user not found"))?;

        let mut cmd = Command::new("polkit-agent-helper-1");
        cmd.arg(user.name);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout =
            pin!(
                FramedRead::new(child.stdout.take().expect("piped"), LinesCodec::new()).peekable()
            );

        assert!(!cookie.contains("\n"));
        stdin.write_all(cookie.as_bytes()).await?;
        stdin.write_all(b"\n").await?;

        while let Some(line) = stdout.next().await {
            let line = dbg!(line?);
            // TODO: Dedicated codec?
            let res = if let Some(prompt_text) = line.strip_prefix("PAM_PROMPT_ECHO_OFF ") {
                prompt.prompt_text(false, prompt_text, "", &[]).await?
            } else if let Some(prompt_text) = line.strip_prefix("PAM_PROMPT_ECHO_ON ") {
                prompt.prompt_text(true, prompt_text, "", &[]).await?
            } else if let Some(msg_text) = line.strip_prefix("PAM_ERROR_MSG ") {
                prompt.display_text(true, msg_text, &[]).await?;
                String::new()
            } else if let Some(msg_text) = line.strip_prefix("PAM_TEXT_INFO ") {
                select! {
                    _ = Peekable::peek(stdout.as_mut()) => {},
                    r = prompt.display_text(false, msg_text, &[]) => {r?}
                }
                String::new()
            } else if line == "SUCCESS" {
                return Ok(());
            } else if line == "FAILURE" {
                bail!("helper binary reported failure")
            } else {
                // TODO: Success/failure handling
                bail!("unknown agent request");
            };

            if res.contains("\n") {
                bail!("response should not include newline")
            }

            stdin.write_all(res.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
        }
        bail!("agent finished unexpectedly")
    }
}
