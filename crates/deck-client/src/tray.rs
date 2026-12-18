//! Only the UI thread creates the platform menu. Disk and host calls
//! run off that thread, including while all windows are closed.
use crate::{home, style};
use anyhow::{Context as _, bail};
use deck_protocol::{
    control::{Command, Link, Reply, Shutdown, ShutdownStatus},
    paths,
};
use gpui_kit::{App, ParentElement as _, div};
use std::{sync::mpsc, time::Duration};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem},
};

struct Tray {
    _icon: TrayIcon,
    status: MenuItem,
    stop: MenuItem,
    cancel: MenuItem,
}
fn tray() -> anyhow::Result<Tray> {
    let image = include_bytes!("../../../assets/app-icon/linux/deck-32.png");
    let mut reader = png::Decoder::new(std::io::Cursor::new(image)).read_info()?;
    let mut pixels = vec![0; reader.output_buffer_size().context("missing icon size")?];
    let info = reader.next_frame(&mut pixels)?;
    let icon = Icon::from_rgba(pixels, info.width, info.height)?;
    let menu = Menu::new();
    let status = MenuItem::new("Starting Deck", false, None);
    let stop = MenuItem::with_id("stop", "Shut down Deck...", true, None);
    let cancel = MenuItem::with_id("cancel", "Cancel shutdown", false, None);
    menu.append_items(&[
        &MenuItem::with_id("open", "Open Home", true, None),
        &status,
        &MenuItem::with_id("restart", "Restart Deck", true, None),
        &stop,
        &cancel,
    ])?;
    let icon = TrayIconBuilder::new()
        .with_tooltip("Deck")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()?;
    Ok(Tray {
        _icon: icon,
        status,
        stop,
        cancel,
    })
}

enum Action {
    Restart,
    Begin,
    Force(String),
    Cancel(String),
}
enum Event {
    Show,
    Quit,
    State(String, Option<String>),
}

fn poll(action: Option<Action>, pending: &mut Option<ShutdownStatus>) -> anyhow::Result<String> {
    let mut link = Link::local()?;
    let command = match action {
        Some(Action::Begin) => Shutdown::Begin,
        Some(Action::Restart) => Shutdown::RestartHost,
        Some(Action::Cancel(ticket)) => Shutdown::Cancel(ticket),
        Some(Action::Force(ticket)) => Shutdown::Stop {
            ticket,
            force: true,
        },
        None => {
            if let Some(status) = pending.as_ref() {
                Shutdown::Poll(status.ticket.clone())
            } else {
                let directory = link.directory()?;
                let sessions = directory.local.sessions;
                let count = |state: &str| sessions.iter().filter(|s| s.state == state).count();
                return Ok(format!(
                    "{} working, {} need approval",
                    count("working"),
                    count("approval")
                ));
            }
        }
    };
    match link.call(Command::Shutdown(command))? {
        Reply::Shutdown(status) if status.pending.is_empty() => {
            link.call(Command::Shutdown(Shutdown::Stop {
                ticket: status.ticket,
                force: false,
            }))?;
            *pending = None;
            Ok("Shutting down".into())
        }
        Reply::Shutdown(status) => {
            let names = status
                .pending
                .iter()
                .take(3)
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let message = format!("Waiting for {} ({names})", status.pending.len());
            *pending = Some(status);
            Ok(message)
        }
        Reply::Done => {
            *pending = None;
            Ok("Request accepted".into())
        }
        _ => bail!("unexpected response to shutdown request"),
    }
}

fn monitor(actions: &mpsc::Receiver<Action>, events: &mpsc::Sender<Event>) -> anyhow::Result<()> {
    let folder = paths::host_dir()?;
    let mut pending = None;
    let mut next = std::time::Instant::now();
    loop {
        let action = match actions.recv_timeout(Duration::from_millis(250)) {
            Ok(action) => Some(action),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
        };
        if folder.join("stopped").exists() || folder.join("reload").exists() {
            events.send(Event::Quit)?;
            return Ok(());
        }
        if folder.join("show").exists() {
            std::fs::remove_file(folder.join("show"))?;
            events.send(Event::Show)?;
        }
        if action.is_some() || std::time::Instant::now() >= next {
            let message = poll(action, &mut pending).unwrap_or_else(|error| {
                tracing::warn!(%error,"tray request");
                pending = None;
                error.to_string()
            });
            events.send(Event::State(
                message,
                pending.as_ref().map(|s| s.ticket.clone()),
            ))?;
            next = std::time::Instant::now()
                + Duration::from_secs(if pending.is_some() { 1 } else { 5 });
        }
    }
}

fn send(sender: &mpsc::Sender<Action>, action: Action) {
    if let Err(error) = sender.send(action) {
        tracing::error!(%error,"tray is disconnected");
    }
}

pub(super) fn start(cx: &mut App) {
    let tray = tray()
        .map_err(|error| tracing::warn!(%error,"desktop tray unavailable"))
        .ok();
    let (sender, actions) = mpsc::channel();
    let (events, receiver) = mpsc::channel();
    cx.background_executor()
        .spawn(async move {
            if let Err(error) = monitor(&actions, &events) {
                tracing::error!(%error,"tray monitor stopped");
            }
        })
        .detach();
    cx.spawn(async move|cx|{
        let mut pending=None;
        let mut confirm=false;
        loop{
            cx.background_executor().timer(Duration::from_millis(100)).await;
            cx.update(|cx|{
                for event in receiver.try_iter(){
                    match event {
                        Event::Quit=>cx.quit(),
                        Event::Show=>home::open(cx),
                        Event::State(text,ticket)=>{
                            pending=ticket;
                            if let Some(tray)=&tray{
                                tray.status.set_text(text);
                                tray.cancel.set_enabled(pending.is_some());
                                tray.stop.set_text(if pending.is_some(){"Force shutdown..."}else{"Shut down Deck..."});
                            }
                        }
                    }
                }
                for event in MenuEvent::receiver().try_iter(){
                    match event.id.as_ref(){
                        "open"=>home::open(cx),
                        "restart"=>send(&sender,Action::Restart),
                        "stop"=>{home::open(cx); confirm=true;},
                        "cancel"=>if let Some(ticket)=pending.clone(){send(&sender,Action::Cancel(ticket));},
                        _=>{}
                    }
                }
                if confirm && let Some(handle)=home::window(cx){
                    confirm=false;
                    let sender=sender.clone();
                    let action=pending.clone().map_or(Action::Begin,Action::Force);
                    let (label,detail)=if matches!(action,Action::Begin){
                        ("Shut down","Stop all local sessions and jobs. Working agents have up to a minute to pause. If any are still busy, Deck stays open. You can cancel from the tray.")
                    }else{
                        ("Force shutdown","Stop all local sessions immediately, including busy agents. Unsaved work may be lost.")
                    };
                    if let Err(error)=handle.update(cx,move|_,window,cx|{
                        style::confirm("Shut down Deck?",label,move||div().child(detail),window,cx,move|_,_|send(&sender,action));
                    }){tracing::warn!(%error,"showing shutdown confirmation");}
                }
            });
        }
    }).detach();
}
