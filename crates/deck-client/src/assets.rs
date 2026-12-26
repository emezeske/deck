//! The client's assets: its own icons, built into the binary, and
//! gpui-kit's for everything else.

use std::borrow::Cow;

use deck_protocol::SurfaceIcon;
use gpui_kit::{AssetSource, Hsla, SharedString, rgb};

pub(crate) struct Assets;

pub(crate) fn application(icon: SurfaceIcon) -> &'static str {
    match icon {
        SurfaceIcon::ClaudeCode => "Claude Code",
        SurfaceIcon::Codex => "Codex",
        SurfaceIcon::Terminal => "Terminal",
        SurfaceIcon::Neovim => "Neovim",
        SurfaceIcon::Files => "Files",
        SurfaceIcon::Output => "Output",
        SurfaceIcon::Git => "Git",
        SurfaceIcon::Markdown => "Markdown",
        SurfaceIcon::Subagent => "Sub-agent",
    }
}

pub(crate) fn tab_title(icon: SurfaceIcon, id: deck_protocol::SurfaceId, title: &str) -> String {
    if title.trim().is_empty() {
        format!("{} #{}", application(icon), id.0)
    } else {
        title.to_owned()
    }
}

#[test]
fn empty_agent_tabs_show_stable_distinct_names() {
    use deck_protocol::SurfaceId;
    for (icon, name) in [
        (SurfaceIcon::ClaudeCode, "Claude Code"),
        (SurfaceIcon::Codex, "Codex"),
    ] {
        assert_eq!(tab_title(icon, SurfaceId(1), ""), format!("{name} #1"));
        assert_eq!(tab_title(icon, SurfaceId(4), " "), format!("{name} #4"));
        assert_eq!(tab_title(icon, SurfaceId(4), "Build"), "Build");
    }
}

gpui_kit::assets::icon_assets!(
    HomeIcons,
    [
        ChevronsDownUp,
        CircleArrowUp,
        Monitor,
        Folder,
        FolderPlus,
        FilePlus,
        ArrowUp,
        ArrowDown,
        ArrowDownUp,
        ArrowLeft,
        ArrowLeftRight,
        ExternalLink,
        GitFork,
        CaseSensitive,
        Check,
        ChevronDown,
        ChevronUp,
        ChevronsUpDown,
        Circle,
        CircleCheck,
        Copy,
        House,
        GitBranch,
        GitCompare,
        ListFilter,
        Menu,
        FunnelX,
        Minus,
        PanelBottom,
        Pencil,
        Plus,
        Regex,
        RotateCw,
        Loader,
        Square,
        SquareCheck,
        WholeWord,
        ChevronLeft,
        ChevronRight,
        RefreshCw,
        Search,
        File,
        FileText,
        FileCode,
        Image,
        Video,
        Music,
        X,
        Link
    ]
);

/// Deck's icons, by the path GPUI asks for. Each is one color: GPUI draws an
/// SVG as a mask in the text color, so the tint comes from `icon_color`.
const ICONS: &[(&str, &[u8])] = &[
    (
        "deck/claude-code.svg",
        include_bytes!("../assets/icons/claude-code.svg"),
    ),
    (
        "deck/codex.svg",
        include_bytes!("../assets/icons/codex.svg"),
    ),
    ("deck/dot.svg", include_bytes!("../assets/icons/dot.svg")),
    (
        "deck/terminal.svg",
        include_bytes!("../assets/icons/terminal.svg"),
    ),
    (
        "deck/neovim.svg",
        include_bytes!("../assets/icons/neovim.svg"),
    ),
];

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if path == "deck/icon.png" {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../../../assets/app-icon/linux/deck-48.png"
            ))));
        }
        if let Some((_, bytes)) = ICONS.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(icon) = HomeIcons.load(path)? {
            return Ok(Some(icon));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

/// The asset path of a surface's tab icon.
pub(crate) fn icon_path(icon: SurfaceIcon) -> &'static str {
    match icon {
        SurfaceIcon::ClaudeCode => "deck/claude-code.svg",
        SurfaceIcon::Codex => "deck/codex.svg",
        SurfaceIcon::Terminal => "deck/terminal.svg",
        SurfaceIcon::Neovim => "deck/neovim.svg",
        SurfaceIcon::Files => "icons/folder.svg",
        SurfaceIcon::Output => "icons/panel-bottom.svg",
        SurfaceIcon::Git => "icons/git-branch.svg",
        SurfaceIcon::Markdown => "icons/file-text.svg",
        SurfaceIcon::Subagent => "icons/bot.svg",
    }
}

#[test]
fn project_toolbar_icons_are_bundled() {
    use gpui_kit::assets::IconName;
    for icon in [
        IconName::GitBranch,
        IconName::GitCompare,
        IconName::Regex,
        IconName::ListFilter,
        IconName::FunnelX,
        IconName::Pencil,
        IconName::ArrowDownUp,
        IconName::ArrowLeftRight,
        IconName::SquareCheck,
        IconName::Square,
        IconName::Circle,
        IconName::CircleArrowUp,
        IconName::CircleCheck,
        IconName::House,
        IconName::PanelBottom,
        IconName::X,
    ] {
        let path = icon.path();
        assert!(Assets.load(&path).unwrap().is_some(), "{path}");
    }
}

/// Each icon's tint matches its program or the Files folder icon.
pub(crate) fn icon_color(icon: SurfaceIcon) -> Hsla {
    rgb(match icon {
        SurfaceIcon::ClaudeCode => 0x00d9_7757,
        SurfaceIcon::Codex => 0x00e6_e6e6,
        SurfaceIcon::Terminal => 0x009a_a0a6,
        SurfaceIcon::Neovim => 0x0057_a143,
        SurfaceIcon::Files => 0x00db_b778,
        SurfaceIcon::Output => 0x0061_afef,
        SurfaceIcon::Git => 0x00f0_6849,
        SurfaceIcon::Markdown => 0x0056_b6c2,
        SurfaceIcon::Subagent => 0x00c6_78dd,
    })
    .into()
}
