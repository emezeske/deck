//! Walk the dump only after releasing the crashed process. The monitor
//! runs the very same executable. Translate its ASLR slide using the
//! address of one function known in both processes.
use anyhow::{Context as _, Result, ensure};
use minidump::{Minidump, MinidumpModuleList, MinidumpSystemInfo, Module as _};
use minidump_unwind::symbols::debuginfo::DebugInfoSymbolProvider;
use std::fmt::Write as _;
use std::path::Path;

pub(super) fn anchor() -> usize {
    describe as *const () as usize
}

pub(super) fn describe(path: &Path, parent: usize) -> Result<String> {
    let dump = Minidump::read_path(path)?;
    let system = dump.get_stream::<MinidumpSystemInfo>()?;
    let modules = dump.get_stream::<MinidumpModuleList>()?;
    let executable = modules
        .module_at_address(parent as u64)
        .context("missing Deck module")?;
    let state = futures::executor::block_on(async {
        let symbols = DebugInfoSymbolProvider::new(&system, &modules).await;
        minidump_processor::process_minidump(&dump, &symbols).await
    })?;
    let index = state.requesting_thread.context("missing crashing thread")?;
    let thread = state.threads.get(index).context("missing thread stack")?;
    let mut text = String::new();
    if let Some(exception) = state.exception_info {
        writeln!(text, "{} at {}", exception.reason, exception.address)?;
    }
    writeln!(
        text,
        "Thread {} {}\n",
        thread.thread_id,
        thread.thread_name.as_deref().unwrap_or("")
    )?;
    ensure!(!thread.frames.is_empty(), "empty crash stack");
    for (number, frame) in thread.frames.iter().take(128).enumerate() {
        write!(text, "{number:>3}  ")?;
        let Some(module) = &frame.module else {
            writeln!(text, "{:#x}", frame.instruction)?;
            continue;
        };
        let mut resolved = false;
        if module.base_address() == executable.base_address() {
            let pc = usize::try_from(frame.instruction)?
                .wrapping_sub(parent)
                .wrapping_add(anchor());
            // backtrace treats its argument as a return address.
            backtrace::resolve(pc.wrapping_add(1) as *mut _, |symbol| {
                if let Some(name) = symbol.name() {
                    if resolved {
                        text.push_str("     ");
                    }
                    resolved = true;
                    write!(text, "{name:#}").expect("String writes cannot fail");
                    if let (Some(file), Some(line)) = (symbol.filename(), symbol.lineno()) {
                        write!(text, " at {}:{line}", file.display())
                            .expect("String writes cannot fail");
                    }
                    text.push('\n');
                }
            });
        }
        if !resolved {
            let code = module.code_file();
            let name = code.rsplit(['/', '\\']).next().unwrap_or(&code);
            writeln!(
                text,
                "{name}+{:#x}",
                frame.instruction.saturating_sub(module.base_address())
            )?;
        }
        if text.len() >= 60 * 1024 {
            break;
        }
    }
    Ok(text)
}
