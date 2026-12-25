//! One local connection across windows. Each connection has a new outbound
//! queue, so old acknowledgements cannot follow a daemon restart.
use super::wire::{self, Deck, Sotto};
use anyhow::{Context as _, Result, ensure};
use futures::{SinkExt as _, channel::mpsc::Sender};
use std::{
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
    sync::{mpsc, oneshot},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::{Pipes::GetNamedPipeServerProcessId, Threading::WaitForSingleObject},
        UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId},
    },
    core::w,
};

pub(super) enum Notice {
    Connected(mpsc::Sender<Deck>),
    Lost,
    Message(Sotto),
}

pub(super) struct Connection {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Connection {
    pub(super) fn start(events: Sender<Notice>) -> Result<Self> {
        let (stop, shutdown) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("Sotto".into())
            .spawn(move || {
                if let Err(error) = run(events, shutdown) {
                    tracing::warn!(%error, "Sotto connection stopped");
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Dropping the sender also wakes an idle pipe read or a retry timer.
        drop(self.stop.take());
        let Some(thread) = self.thread.take() else {
            return;
        };
        // SAFETY: The join handle owns this thread handle throughout the wait.
        if unsafe { WaitForSingleObject(HANDLE(thread.as_raw_handle()), 2000) } != WAIT_OBJECT_0 {
            tracing::error!("Sotto connection did not stop");
        } else if thread.join().is_err() {
            tracing::error!("Sotto connection panicked");
        }
    }
}

// The updater builds elsewhere. Installed clients get the original
// checkout from the installer, dev clients from their debug directory.
fn daemon_path(client: &Path, state: &Path) -> Result<PathBuf> {
    let source = if client.ends_with("target/debug/deck-client.exe") {
        client
            .ancestors()
            .nth(3)
            .context("Missing Deck checkout")?
            .to_owned()
    } else {
        #[derive(serde::Deserialize)]
        struct Installation {
            source: Option<PathBuf>,
        }
        let install = std::fs::read(state.join("install.json"))?;
        serde_json::from_slice::<Installation>(&install)?
            .source
            .context("This Deck was installed without a checkout")?
    };
    ensure!(source.is_absolute(), "Expected absolute Deck source path");
    Ok(source
        .parent()
        .context("Missing checkout directory")?
        .join("sotto/build/sotto.exe"))
}

fn connect(daemon: &Path) -> Result<Option<NamedPipeClient>> {
    let mut expected = 0;
    let mut actual = 0;
    // SAFETY: Only obtain a process ID from the borrowed tray window.
    unsafe {
        let Ok(window) = FindWindowW(w!("SottoWindow"), w!("Sotto")) else {
            return Ok(None);
        };
        ensure!(
            GetWindowThreadProcessId(window, Some(&raw mut expected)) != 0,
            "Sotto window closed"
        );
    }
    let pipe = ClientOptions::new()
        .security_qos_flags(0)
        .open(wire::name(expected))?;
    // SAFETY: Borrow the connected instance and a writable scalar.
    unsafe {
        GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &raw mut actual)?;
    }
    ensure!(
        expected == actual && wire::executable(actual)? == daemon,
        "Unexpected Sotto server"
    );
    Ok(Some(pipe))
}

async fn session(
    mut pipe: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    events: &mut Sender<Notice>,
) -> Result<()> {
    wire::write(
        &mut pipe,
        &Deck::Register {
            version: wire::VERSION,
        },
    )
    .await?;
    let ready =
        tokio::time::timeout(Duration::from_secs(2), wire::read::<Sotto>(&mut pipe)).await??;
    ensure!(
        matches!(
            ready,
            Sotto::Ready {
                version: wire::VERSION
            }
        ),
        "Incompatible Sotto protocol"
    );
    let (out, mut replies) = mpsc::channel(16);
    events.send(Notice::Connected(out)).await?;
    let (mut reader, mut writer) = tokio::io::split(pipe);
    let incoming = async {
        loop {
            let message = wire::read(&mut reader).await?;
            events.send(Notice::Message(message)).await?;
        }
    };
    let outgoing = async {
        while let Some(message) = replies.recv().await {
            wire::write(&mut writer, &message).await?;
        }
        Ok(())
    };
    tokio::select! {result=incoming=>result,result=outgoing=>result}
}

fn run(events: Sender<Notice>, shutdown: oneshot::Receiver<()>) -> Result<()> {
    let daemon = daemon_path(
        &std::env::current_exe()?,
        &deck_protocol::paths::state_dir()?,
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::select! {
                _ = shutdown => Ok(()),
                result = reconnect(events, &daemon) => result,
            }
        })
}

async fn reconnect(mut events: Sender<Notice>, daemon: &Path) -> Result<()> {
    let mut reported = false;
    while !events.is_closed() {
        match connect(daemon) {
            Ok(Some(pipe)) => {
                if let Err(error) = session(pipe, &mut events).await {
                    tracing::debug!(%error,"Sotto disconnected");
                }
                events.send(Notice::Lost).await?;
                reported = false;
            }
            Ok(None) => reported = false,
            Err(error) if !reported => {
                tracing::warn!(%error,"Sotto unavailable");
                reported = true;
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    #[test]
    fn installed_and_debug_clients_pin_the_same_sibling_daemon() -> Result<()> {
        let state = tempfile::tempdir()?;
        let source = Path::new(r"C:\user\code\deck");
        let debug = source.join("target/debug/deck-client.exe");
        let installed = Path::new(r"C:\user\Deck\bin\deck-client.exe");
        let expected = Path::new(r"C:\user\code\sotto\build\sotto.exe");
        assert_eq!(daemon_path(&debug, state.path())?, expected);
        assert!(daemon_path(installed, state.path()).is_err());
        std::fs::write(
            state.path().join("install.json"),
            serde_json::json!({"source":source}).to_string(),
        )?;
        assert_eq!(daemon_path(installed, state.path())?, expected);
        assert_ne!(
            daemon_path(installed, state.path())?,
            Path::new(r"C:\other\sotto\build\sotto.exe")
        );
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_cannot_reuse_a_receipt_queue_or_accept_a_different_version() -> Result<()> {
        let (mut events, mut notices) = futures::channel::mpsc::channel(2);
        for version in [2, 1, 1] {
            let (client, mut server) = tokio::io::duplex(1024);
            wire::write(&mut server, &Sotto::Ready { version }).await?;
            if version != 1 {
                assert!(
                    tokio::time::timeout(Duration::from_secs(2), session(client, &mut events))
                        .await?
                        .is_err()
                );
                assert!(notices.try_recv().is_err());
                continue;
            }
            let sender = async {
                assert!(matches!(
                    wire::read::<Deck>(&mut server).await?,
                    Deck::Register { version: 1 }
                ));
                let Some(Notice::Connected(sender)) = notices.next().await else {
                    anyhow::bail!("Expected a connection")
                };
                drop(server);
                Ok::<_, anyhow::Error>(sender)
            };
            let (ended, sender) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(session(client, &mut events), sender)
            })
            .await?;
            assert!(ended.is_err());
            assert!(sender?.try_send(Deck::Finish { id: 1 }).is_err());
        }
        Ok(())
    }
}
