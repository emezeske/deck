//! Local Sotto/Deck protocol v1. Both projects build independently.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{os::windows::io::OwnedHandle, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use windows::Win32::{
    Foundation::HANDLE,
    Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics},
    System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    },
};
use windows::core::PWSTR;

pub(super) const VERSION: u32 = 1;
const LIMIT: usize = 256 * 1024;

pub(super) fn name(pid: u32) -> String {
    format!(r"\\.\pipe\Sotto.Deck.{pid}")
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum Deck {
    Register {
        version: u32,
    },
    Start {
        window: isize,
        token: isize,
        reply: bool,
    },
    Context {
        id: u64,
        label: String,
        terms: Vec<String>,
    },
    Finish {
        id: u64,
    },
    Cancel {
        id: u64,
    },
    Result {
        id: u64,
        outcome: Outcome,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum Sotto {
    Ready {
        version: u32,
    },
    Begin {
        id: u64,
        window: isize,
        token: isize,
        reply: bool,
    },
    Refused {
        token: isize,
    },
    Preview {
        id: u64,
        stable: String,
        tentative: String,
    },
    Cancel {
        id: u64,
    },
    Commit {
        id: u64,
        text: String,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Inserted,
    Held,
    Unknown,
}

pub(super) async fn read<T: serde::de::DeserializeOwned>(
    input: &mut (impl AsyncRead + Unpin),
) -> Result<T> {
    let mut size = [0; 4];
    input.read_exact(&mut size[..1]).await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        input.read_exact(&mut size[1..]).await?;
        let len = u32::from_le_bytes(size) as usize;
        ensure!((1..=LIMIT).contains(&len), "Invalid local frame size");
        let mut bytes = vec![0; len];
        input.read_exact(&mut bytes).await?;
        Ok(serde_json::from_slice(&bytes)?)
    })
    .await?
}

pub(super) async fn write(
    output: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    ensure!(bytes.len() <= LIMIT, "Local frame too large");
    tokio::time::timeout(Duration::from_secs(2), async {
        output
            .write_all(&u32::try_from(bytes.len())?.to_le_bytes())
            .await?;
        output.write_all(&bytes).await?;
        Ok(())
    })
    .await?
}

fn login(process: HANDLE) -> Result<(i32, u32)> {
    let mut token = HANDLE::default();
    let mut info = TOKEN_STATISTICS::default();
    let mut len = 0;
    // SAFETY: Query-only token, owned until after the fixed-size query.
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &raw mut token)?;
        let _owner = <OwnedHandle as std::os::windows::io::FromRawHandle>::from_raw_handle(token.0);
        GetTokenInformation(
            token,
            TokenStatistics,
            Some(std::ptr::from_mut(&mut info).cast()),
            u32::try_from(size_of_val(&info))?,
            &raw mut len,
        )?;
    }
    Ok((
        info.AuthenticationId.HighPart,
        info.AuthenticationId.LowPart,
    ))
}

pub(super) fn executable(pid: u32) -> Result<std::path::PathBuf> {
    let mut data = [0; 1024];
    let mut count = u32::try_from(data.len())?;
    // SAFETY: Hold the kernel process object for both checks. The buffer
    // and count specify the writable UTF-16 capacity, in code units.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let _owner =
            <OwnedHandle as std::os::windows::io::FromRawHandle>::from_raw_handle(process.0);
        ensure!(
            login(process)? == login(GetCurrentProcess())?,
            "Different logon"
        );
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(data.as_mut_ptr()),
            &raw mut count,
        )?;
    }
    Ok(String::from_utf16(&data[..count as usize])?.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_frames_and_versioned_messages() {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
            let mut frame = Vec::new();
            write(&mut frame,&Sotto::Commit{id:7,text:"音".into()}).await.unwrap();
            assert!(matches!(read::<Sotto>(&mut frame.as_slice()).await.unwrap(),Sotto::Commit{id:7,text} if text=="音"));
            assert!(read::<Deck>(&mut u32::MAX.to_le_bytes().as_slice()).await.is_err());
            assert!(read::<Sotto>(&mut &frame[..frame.len()-1]).await.is_err());
            assert!(serde_json::from_str::<Deck>(r#"{"op":"result","id":1,"outcome":"send"}"#).is_err());
        });
    }
}
