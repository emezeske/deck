//! Compare the installed agent interfaces across upgrades. No user messages,
//! account queries or model calls. Keep the output safe to diff and share.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use crate::{CommandResult, Outcome, UsageError};

type Check<T> = Result<T, Box<dyn Error>>;

pub(crate) fn run(arguments: &[String]) -> CommandResult {
    if !arguments.is_empty() {
        return Err(UsageError("agent-compatibility takes no arguments".into()));
    }
    let home = tempfile::tempdir().map_err(|error| UsageError(error.to_string()))?;
    codex(home.path()).map_err(|error| UsageError(format!("checking Codex: {error}")))?;
    claude(home.path()).map_err(|error| UsageError(format!("checking Claude: {error}")))?;
    Ok(Outcome::Passed)
}

fn agent(home: &Path, name: &str) -> Command {
    // Windows installs codex.cmd through npm. Direct .exe lookup can instead
    // find a different version bundled with an editor later on PATH.
    #[cfg(windows)]
    let mut command = {
        let mut shell = Command::new("cmd.exe");
        shell.args(["/d", "/c", name]);
        shell
    };
    #[cfg(not(windows))]
    let mut command = Command::new(name);

    command.current_dir(home).env_clear();
    for key in [
        "PATH",
        "PATHEXT",
        "COMSPEC",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "SHELL",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("roaming"))
        .env("LOCALAPPDATA", home.join("local"))
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        // Keep even a CLI that consults the OS keychain on the local fixture.
        .env("ANTHROPIC_API_KEY", "deck-local-test")
        .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1");
    command
}

fn initialize(command: &mut Command, request: &Value, reply: fn(&Value) -> bool) -> Check<Value> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Codex can exit on EOF before dispatching initialize. Keep stdin open
    // until the matching response, then close and reap even on bad JSON.
    let response = (|| -> Check<Value> {
        writeln!(child.stdin.as_mut().expect("piped stdin"), "{request}")?;
        for line in BufReader::new(child.stdout.as_mut().expect("piped stdout")).lines() {
            let event = serde_json::from_str(&line?)?;
            if reply(&event) {
                return Ok(event);
            }
        }
        Err("missing initialize response".into())
    })();
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!("initialization exited with {}", output.status).into());
    }
    response
}

fn names(group: &str, values: &Value, pointer: &str, required: &[&str]) -> Check<()> {
    let entries = values
        .as_array()
        .ok_or_else(|| format!("missing {group} list"))?;
    let mut names = BTreeSet::new();
    for entry in entries {
        let Some(name) = entry
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty() && !name.contains(char::is_control))
        else {
            return Err(format!("malformed {group} entry").into());
        };
        if !names.insert(name) {
            return Err(format!("duplicate {group} entry: {name}").into());
        }
    }
    for name in required {
        if !names.contains(name) {
            return Err(format!("missing {group} {name}").into());
        }
    }
    println!("{group} ({})", names.len());
    for name in names {
        println!("  {name}");
    }
    Ok(())
}

fn codex(home: &Path) -> Check<()> {
    fs::create_dir(home.join("codex"))?;
    let hello = initialize(
        agent(home, "codex").arg("app-server"),
        &json!({"method":"initialize","id":1,"params":{"clientInfo":{"name":"deck","version":"0"}}}),
        |event| event["id"] == 1,
    )?;
    let version = hello["result"]["userAgent"]
        .as_str()
        .and_then(|value| value.split_whitespace().next())
        .ok_or("missing userAgent")?;
    println!("Codex {}", version.strip_prefix("deck/").unwrap_or(version));

    let status = agent(home, "codex")
        .args(["app-server", "generate-json-schema", "--out", "schema"])
        .output()?
        .status;
    if !status.success() {
        return Err(format!("schema generation exited with {status}").into());
    }
    for (group, required) in [
        (
            "ClientRequest",
            &[
                "initialize",
                "thread/start",
                "thread/read",
                "thread/resume",
                "thread/turns/list",
                "thread/fork",
                "thread/inject_items",
                "turn/start",
                "turn/interrupt",
                "turn/steer",
            ][..],
        ),
        (
            "ServerRequest",
            &[
                "item/commandExecution/requestApproval",
                "item/tool/requestUserInput",
            ],
        ),
        (
            "ServerNotification",
            &[
                "item/agentMessage/delta",
                "item/completed",
                "turn/completed",
            ],
        ),
    ] {
        let file = File::open(home.join("schema").join(format!("{group}.json")))?;
        let schema: Value = serde_json::from_reader(file)?;
        names(
            group,
            &schema["oneOf"],
            "/properties/method/enum/0",
            required,
        )?;
    }
    Ok(())
}

fn claude(home: &Path) -> Check<()> {
    let hello = initialize(
        agent(home, "claude").args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompts",
            "host",
            "--permission-prompt-tool",
            "stdio",
            "--strict-mcp-config",
            "--setting-sources",
            "project",
        ]),
        &json!({"type":"control_request","request_id":"deck","request":{"subtype":"initialize"}}),
        |event| event["type"] == "control_response" && event["response"]["request_id"] == "deck",
    )?;
    let response = &hello["response"]["response"];
    let version = response["claude_code_version"]
        .as_str()
        .ok_or("missing claude_code_version")?;
    println!("Claude Code {version}");
    names(
        "commands",
        &response["commands"],
        "/name",
        &["compact", "model"],
    )?;
    names("capabilities", &response["capabilities"], "", &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_extensions_are_fine_but_a_missing_request_fails() {
        let requests = json!([{"name":"new"},{"name":"question"}]);
        names("requests", &requests, "/name", &["question"]).unwrap();
        assert!(names("requests", &requests, "/name", &["approval"]).is_err());
    }

    #[test]
    fn a_schema_change_cannot_silently_shorten_the_report() {
        let entries = json!([{"name":"one"},{"renamed":"two"}]);
        assert!(names("commands", &entries, "/name", &["one"]).is_err());
        assert!(names("capabilities", &json!(["one", "one"]), "", &[]).is_err());
        assert!(names("capabilities", &json!(["one\ntwo"]), "", &[]).is_err());
    }
}
