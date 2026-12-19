use super::{C, Directory, Link, Reply, emit, scope};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::patch::Request;
use serde_json::json;

#[derive(clap::Args)]
pub(super) struct Options {
    #[arg(required_unless_present_any = ["show","save"], conflicts_with_all = ["show","save"])]
    machine: Option<String>,
    /// Prepare and save locally without contacting a receiver.
    #[arg(long,conflicts_with_all=["show","id","dry_run"])]
    save: bool,
    /// Compare with a local mark instead of HEAD.
    #[arg(long,conflicts_with_all=["id","show"])]
    since: Option<String>,
    /// Reuse an immutable patch from this machine.
    #[arg(long, conflicts_with = "show")]
    id: Option<String>,
    /// Print the stored diff and its source revision.
    #[arg(long, conflicts_with = "dry_run")]
    show: Option<String>,
    /// Check and undo this delivery, or the exact original change on its source.
    #[arg(long, requires = "id")]
    reverse: bool,
    /// Verify the destination and save the source patch without publishing files.
    #[arg(long)]
    dry_run: bool,
    /// Literal files or folders relative to the project root.
    #[arg(last=true,conflicts_with_all=["id","show"])]
    paths: Vec<String>,
}

pub(super) fn run(
    json: bool,
    directory: &Directory,
    project: &str,
    options: Options,
) -> anyhow::Result<()> {
    let command = |request| C::Patch {
        project: project.to_owned(),
        request,
    };
    let show = options.show.is_some();
    let request = match options.id.or(options.show) {
        Some(id) => Request::Load { id },
        None => Request::Create {
            since: options.since,
            scope: scope(&options.paths),
        },
    };
    let Reply::Patch { id, patch } = Link::local()?.call(command(request))? else {
        bail!("expected patch")
    };
    let mut data = json!({"id":id,"head":patch.head,"since":patch.since,"paths":patch.paths});
    if options.save {
        return emit(
            json,
            &data,
            format!("Saved {id}\n{}", patch.paths.join("\n")),
        );
    }
    if show {
        let diff = String::from_utf8_lossy(&patch.diff);
        data["diff"] = json!(diff);
        return emit(json, &data, format!("{id}  base {}\n{diff}", patch.head));
    }
    let target = options.machine.context("choose a destination machine")?;
    ensure!(
        options.reverse || directory.machine(&target)?.key != directory.local.key,
        "choose another machine"
    );
    let paths = patch.paths.join("\n");
    let Reply::Text(state) = Link::target(directory, &target)?
        .call(command(Request::Deliver {
            id: id.clone(),
            patch,
            reverse: options.reverse,
            dry_run: options.dry_run,
        }))
        .with_context(|| format!("checking patch {id} on {target}"))?
    else {
        bail!("expected delivery status")
    };
    data["state"] = json!(state);
    data["machine"] = json!(target);
    data["dry_run"] = json!(options.dry_run);
    data["reverse"] = json!(options.reverse);
    emit(json, &data, format!("{state}  {id}\n{paths}"))
}
