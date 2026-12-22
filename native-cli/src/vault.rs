use crate::args::VaultCommand;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
};

// A fallible pipe operation must never strand a child before wait().
struct Helper(Child);
impl Drop for Helper {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub fn run(db: &rusqlite::Connection, scope: &str, action: &VaultCommand) -> Result<Value> {
    // Only the signed macOS helper interacts with files and Keychain.
    let helper = std::env::current_exe()?
        .parent()
        .context("missing_executable")?
        .join("MnemoDelivery.app/Contents/MacOS/MnemoDelivery");
    ensure!(helper.is_file(), "vault_not_installed");
    let mut hash = blake3::Hasher::new();
    let id: Vec<u8> = db.query_row("SELECT id FROM library_identity", [], |row| row.get(0))?;
    hash.update(&id);
    hash.update(scope.as_bytes());
    let mut request = serde_json::to_value(action)?;
    request["space"] = json!(hash.finalize().to_hex().as_str());
    let mut child = Helper(
        Command::new(helper)
            .arg("--vault")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    child
        .0
        .stdin
        .take()
        .context("vault_unavailable")?
        .write_all(&serde_json::to_vec(&request)?)?;
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().context("vault_unavailable")?).read_line(&mut line)?;
    let reply: Value = serde_json::from_str(&line).context("vault_unavailable")?;
    // Only the helper responsible for a live grant outlives the reply.
    if matches!(action, VaultCommand::Request { .. }) && reply["status"] == "ready" {
        std::thread::Builder::new()
            .name("mnemo-grant".into())
            .spawn(move || {
                let mut helper = child;
                let _ = helper.0.wait();
            })?;
    } else {
        child.0.wait()?;
    }
    if let Some(error) = reply["error"].as_str() {
        match error {
            "cancelled" => bail!("cancelled"),
            "not_found" => bail!("not_found"),
            "provider_disabled" => bail!("provider_disabled"),
            "keychain" => bail!("keychain"),
            "busy" => bail!("busy"),
            "invalid_input" => bail!("invalid_input"),
            _ => bail!("vault_failed"),
        }
    }
    Ok(reply)
}
