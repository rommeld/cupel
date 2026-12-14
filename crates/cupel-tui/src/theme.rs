//! The TUI palette every style the transcript and chrome use, in one [`Theme`] value.
//!
//! As a struct, the visual hierarchy of turn is a single reviewable unit,
//!
//! `task` and `answer` are the emphasized endpoints of a turn (what was asked, what
//! came out).
//! Reasoning and tool traffic are the de emphasized middle, errors/notices keep their
//! conventional terminal colors.
//!
//! A theme is data, not a set of global constants, the render pass gets the active
//! `&Theme` as a parameter and reads its fields, so a different theme restyles the
//! whole screen on the next frame.
//!
//! [`CUPEL`] is the built in default, using the terminal's own colors. Other
//! themes come from JSON files in `~/.cupel/themes` (see `from_file`).
//! [`registry`] hands them out as `Arc<Theme>`, shared, reference counted values
//! that the sessions, the App and the event loop can all hold at once.
//!
//! CUPEL is a true `const`, ratatui's `Style` constructor, `fg`, `bg`, and `add_modifier`
//! are const fns. Note the chained `add_modifier` calls where two modifiers combine.
//! The `|` operator (BitOr) is not a const fn, so combining `DIM` and `ITALIC` with it
//! would not compile here.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use cupel_coding_agent::themes::{FileAppearance, Rgb, ThemeFile};
use ratatui::style::{Color, Modifier, Style};

/// Every style the TUI paints, with, one field per role. A field names what the style
/// is for (`answer`), not how it looks (`magenta`), so each theme can pick its own
/// look for the same role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub id: Cow<'static, str>,
    pub name: Cow<'static, str>,
    pub appearance: Appearance,
    pub file: Option<PathBuf>,
    pub base: Style,
    pub task: Style,
    pub question: Style,
    pub assistant: Style,
    pub answer: Style,
    pub answer_label: Style,
    pub reasoning_header: Style,
    pub reasoning: Style,
    pub tool_header: Style,
    pub detail: Style,
    pub error: Style,
    pub notice: Style,
    pub diff_add: Style,
    pub diff_del: Style,
    pub diff_ctx: Style,
    pub prompt: Style,
    pub chrome: Style,
    pub scroll_marker: Style,
    pub pane_border: Style,
    pub selected: Style,
    pub scrollbar_thumb: Style,
    pub popup: Style,
    pub popup_selected: Style,
    pub popup_row: Style,

    pub md_heading: Style,
    pub md_bold: Style,
    pub md_italic: Style,
    pub md_strike: Style,
    pub md_code: Style,
    pub md_code_block: Style,
    pub md_quote: Style,
    pub md_bullet: Style,
    pub md_link: Style,
    pub md_link_url: Style,
    pub md_rule: Style,
    pub md_table_header: Style,
}

/// Which background a theme is made for, as shown by `/themes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Terminal,
    Dark,
    Light,
}

impl core::fmt::Display for Appearance {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Terminal => "terminal colors",
            Self::Dark => "dark",
            Self::Light => "light",
        })
    }
}

const ACCENT: Style = Style::new().fg(Color::Cyan);
const CODE: Style = Style::new().bg(Color::Rgb(15, 20, 30));
// Midtone purple remains readable on black and white terminals.
const ANSWER: Style = Style::new().fg(Color::Rgb(130, 107, 162));

/// Cupel leaves the terminal background visible outside user messages and code.
pub const CUPEL: Theme = Theme {
    id: Cow::Borrowed("cupel"),
    name: Cow::Borrowed("Cupel"),
    appearance: Appearance::Terminal,
    file: None,
    base: Style::new(),
    task: Style::new()
        .fg(Color::Rgb(214, 242, 255))
        .bg(Color::Rgb(23, 50, 66)),
    question: Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    assistant: Style::new(),
    answer: ANSWER,
    answer_label: ANSWER.add_modifier(Modifier::BOLD),
    reasoning_header: Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
    // A midtone that stays readable against both black and white.
    reasoning: Style::new().fg(Color::Rgb(0x70, 0x77, 0x80)),
    tool_header: ACCENT,
    detail: Style::new(),
    error: Style::new().fg(Color::Red),
    notice: Style::new().fg(Color::Yellow),
    // Green/red is the universal diff convention. The context says receded.
    diff_add: Style::new().fg(Color::Green),
    diff_del: Style::new().fg(Color::Red),
    diff_ctx: Style::new().fg(Color::DarkGray),
    prompt: ACCENT.add_modifier(Modifier::BOLD),
    chrome: Style::new().add_modifier(Modifier::DIM),
    scroll_marker: Style::new()
        .fg(Color::Yellow)
        .add_modifier(Modifier::UNDERLINED)
        .remove_modifier(Modifier::DIM),
    pane_border: Style::new().fg(Color::DarkGray),
    selected: Style::new()
        .fg(Color::LightBlue)
        .add_modifier(Modifier::BOLD)
        .remove_modifier(Modifier::DIM),
    scrollbar_thumb: ACCENT,
    popup: Style::new(),
    popup_selected: Style::new().add_modifier(Modifier::BOLD),
    popup_row: ACCENT,
    md_heading: Style::new()
        .add_modifier(Modifier::BOLD)
        .add_modifier(Modifier::UNDERLINED),
    md_bold: Style::new().add_modifier(Modifier::BOLD),
    md_italic: Style::new().add_modifier(Modifier::ITALIC),
    md_strike: Style::new().add_modifier(Modifier::CROSSED_OUT),
    md_code: CODE.fg(Color::Rgb(255, 202, 136)),
    md_code_block: CODE.fg(Color::Rgb(192, 197, 206)),
    md_quote: Style::new()
        .add_modifier(Modifier::DIM)
        .add_modifier(Modifier::ITALIC),
    md_bullet: ACCENT,
    md_link: ACCENT.add_modifier(Modifier::UNDERLINED),
    md_link_url: Style::new().add_modifier(Modifier::DIM),
    md_rule: Style::new().add_modifier(Modifier::DIM),
    md_table_header: Style::new().add_modifier(Modifier::BOLD),
};

/// The 15 colors from which `from_palette` builds every style role.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Color,
    pub fg: Color,
    pub surface: Color,
    pub raised: Color,
    pub selection: Color,
    pub border: Color,
    pub muted: Color,
    pub red: Color,
    pub green: Color,
    pub yellow: Color,
    pub magenta: Color,
    pub cyan: Color,
    pub heading: Color,
    pub emphasis: Color,
    pub link: Color,
}

impl Theme {
    /// Build an opaque theme with `CUPEL`'s hierarchy in a palette's colors.
    /// Headings, bold, italic, and links get the palette's Markdown accents.
    #[must_use]
    pub fn from_palette(
        id: &'static str,
        name: &'static str,
        appearance: Appearance,
        palette: Palette,
    ) -> Self {
        let Palette {
            bg,
            fg,
            surface,
            raised,
            selection,
            border,
            muted,
            red,
            green,
            yellow,
            magenta,
            cyan,
            heading,
            emphasis,
            link,
        } = palette;
        let popup_accent = readable_on(readable_on(cyan, raised), bg);
        let answer = Style::new().fg(readable_on(magenta, bg));
        let accent = |color| readable_on(readable_on(color, surface), bg);
        Self {
            id: Cow::Borrowed(id),
            name: Cow::Borrowed(name),
            appearance,
            file: None,
            base: Style::new().fg(fg).bg(bg),
            task: Style::new().fg(fg).bg(surface),
            question: Style::new().fg(yellow).add_modifier(Modifier::BOLD),
            assistant: Style::new().fg(fg),
            answer,
            answer_label: answer.add_modifier(Modifier::BOLD),
            reasoning_header: Style::new()
                .fg(readable_on(green, bg))
                .add_modifier(Modifier::BOLD),
            reasoning: Style::new().fg(blend_quarter(fg, muted)),
            tool_header: Style::new().fg(cyan),
            detail: Style::new(),
            error: Style::new().fg(red),
            notice: Style::new().fg(yellow),
            diff_add: Style::new().fg(green),
            diff_del: Style::new().fg(red),
            diff_ctx: Style::new().fg(muted),
            prompt: Style::new()
                .fg(readable_on(readable_on(cyan, surface), bg))
                .add_modifier(Modifier::BOLD),
            // Explicit muted colors are consistent across terminals, unlike DIM.
            chrome: Style::new().fg(muted),
            scroll_marker: Style::new().fg(bg).bg(yellow),
            pane_border: Style::new().fg(border),
            selected: Style::new().bg(selection),
            scrollbar_thumb: Style::new().fg(muted),
            popup: Style::new().fg(fg).bg(raised),
            popup_selected: Style::new().add_modifier(Modifier::REVERSED),
            popup_row: Style::new().fg(popup_accent),
            md_heading: Style::new()
                .fg(accent(heading))
                .add_modifier(Modifier::BOLD)
                .add_modifier(Modifier::UNDERLINED),
            md_bold: Style::new()
                .fg(accent(emphasis))
                .add_modifier(Modifier::BOLD),
            md_italic: Style::new()
                .fg(accent(emphasis))
                .add_modifier(Modifier::ITALIC),
            md_strike: Style::new().add_modifier(Modifier::CROSSED_OUT),
            md_code: Style::new().fg(readable_on(cyan, bg)).bg(bg),
            md_code_block: Style::new().fg(fg).bg(bg),
            md_quote: Style::new().fg(muted).add_modifier(Modifier::ITALIC),
            md_bullet: Style::new().fg(accent(cyan)),
            md_link: Style::new()
                .fg(accent(link))
                .add_modifier(Modifier::UNDERLINED),
            md_link_url: Style::new().fg(muted),
            md_rule: Style::new().fg(muted),
            md_table_header: Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// A theme from a file in `~/.cupel/themes`, palette colors mapped to
    /// style roles, with the file's id, name, and path.
    #[must_use]
    pub fn from_file(file: &ThemeFile) -> Self {
        let colors = file.palette;
        let palette = Palette {
            bg: color(colors.bg),
            fg: color(colors.fg),
            surface: color(colors.surface),
            raised: color(colors.raised),
            selection: color(colors.selection),
            border: color(colors.border),
            muted: color(colors.muted),
            red: color(colors.red),
            green: color(colors.green),
            yellow: color(colors.yellow),
            magenta: color(colors.magenta),
            cyan: color(colors.cyan),
            heading: color(colors.heading),
            emphasis: color(colors.emphasis),
            link: color(colors.link),
        };
        let appearance = match file.appearance {
            FileAppearance::Dark => Appearance::Dark,
            FileAppearance::Light => Appearance::Light,
        };
        let mut theme = Self {
            id: Cow::Owned(file.id.clone()),
            name: Cow::Owned(file.name.clone()),
            file: Some(file.path.clone()),
            ..Self::from_palette("", "", appearance, palette)
        };
        if let Some(header) = colors.reasoning_header {
            theme.reasoning_header = theme.reasoning_header.fg(color(header));
        }
        theme
    }
}

const fn blend_quarter(foreground: Color, muted: Color) -> Color {
    const fn blend(foreground: u8, muted: u8) -> u8 {
        ((foreground as u16 * 3 + muted as u16) / 4) as u8
    }
    match (foreground, muted) {
        (Color::Rgb(r, g, b), Color::Rgb(mr, mg, mb)) => {
            Color::Rgb(blend(r, mr), blend(g, mg), blend(b, mb))
        }
        _ => foreground,
    }
}

/// Keep a palette accent readable on `surface` (at least WCAG 4.5:1) by
/// darkening or lightening it only as much as needed while preserving hue.
pub(crate) fn readable_on(accent: Color, surface: Color) -> Color {
    const TARGET: f64 = 4.5;
    let (Color::Rgb(r, g, b), Color::Rgb(sr, sg, sb)) = (accent, surface) else {
        return accent;
    };
    let bg = Rgb(sr, sg, sb);
    if cupel_coding_agent::themes::contrast(Rgb(r, g, b), bg) >= TARGET {
        return accent;
    }
    let black = Rgb(0, 0, 0);
    let white = Rgb(255, 255, 255);
    let toward = if cupel_coding_agent::themes::contrast(black, bg)
        >= cupel_coding_agent::themes::contrast(white, bg)
    {
        black
    } else {
        white
    };
    let mut lo = 0_u16;
    let mut hi = 256_u16;
    let mut best = toward;
    while lo < hi {
        let mid = lo.midpoint(hi);
        let mix = |from: u8, to: u8| {
            let blended = (u16::from(from) * (256 - mid) + u16::from(to) * mid + 128) / 256;
            u8::try_from(blended).unwrap_or(u8::MAX)
        };
        let candidate = Rgb(mix(r, toward.0), mix(g, toward.1), mix(b, toward.2));
        if cupel_coding_agent::themes::contrast(candidate, bg) >= TARGET {
            best = candidate;
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    color(best)
}

/// A theme file's color as a ratatui color.
const fn color(Rgb(red, green, blue): Rgb) -> Color {
    Color::Rgb(red, green, blue)
}

/// Every theme `/themes` can switch to, shared without copying its styles.
/// `cupel` comes first at `themes[0]` (the default), then theme files in
/// file name order. A file with an existing id replaces it in place.
#[must_use]
pub fn registry(files: &[ThemeFile]) -> Vec<Arc<Theme>> {
    let mut themes = vec![Arc::new(CUPEL)];
    for file in files {
        let theme = Arc::new(Theme::from_file(file));
        match themes.iter_mut().find(|slot| slot.id == theme.id) {
            Some(slot) => *slot = theme,
            None => themes.push(theme),
        }
    }
    themes
}

/// Find a theme by its exact id.
#[must_use]
pub fn find(themes: &[Arc<Theme>], id: &str) -> Option<Arc<Theme>> {
    themes.iter().find(|theme| theme.id == id).cloned()
}

/// Resolve a settings.json theme id. No value means the default, an unknown
/// id returns a warning so callers can fall back without blocking startup.
pub fn from_settings(themes: &[Arc<Theme>], id: Option<&str>) -> Result<Arc<Theme>, String> {
    let Some(id) = id else {
        return Ok(Arc::clone(&themes[0]));
    };
    find(themes, id).ok_or_else(|| {
        format!(
            "warning: unknown theme {id:?} in settings.json - using cupel (/themes lists the themes)"
        )
    })
}

/// Repository JSON examples, never the user's home, for deterministic tests.
#[cfg(test)]
pub(crate) fn example_themes() -> Vec<Arc<Theme>> {
    let home = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (files, warnings) = cupel_coding_agent::themes::load_theme_files(Some(&home));
    assert!(warnings.is_empty(), "{warnings:?}");
    registry(&files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_is_found_by_its_id() {
        let themes = example_themes();
        for theme in &themes {
            assert_eq!(
                find(&themes, &theme.id).map(|found| found.name.clone()),
                Some(theme.name.clone())
            );
            assert!(!theme.id.is_empty());
            assert!(
                theme.id.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
                "{}",
                theme.id
            );
        }
        let mut ids: Vec<&str> = themes.iter().map(|theme| theme.id.as_ref()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), themes.len());
        assert!(find(&themes, "dracula").is_none());
        assert!(find(&themes, "Nightfox").is_none(), "ids are exact");
    }

    #[test]
    fn cupel_is_the_only_builtin_and_remains_the_default() {
        let builtins = registry(&[]);
        assert_eq!(builtins.len(), 1);
        assert_eq!(builtins[0].id, "cupel");
        assert_eq!(builtins[0].appearance, Appearance::Terminal);
        assert_eq!(from_settings(&builtins, None).unwrap().id, "cupel");
        assert!(from_settings(&builtins, Some("nightfox")).is_err());
        assert_eq!(CUPEL.base, Style::new());
        let themes = example_themes();
        assert_eq!(from_settings(&themes, None).unwrap().id, "cupel");
        for (id, appearance) in [
            ("arcade-light", Appearance::Light),
            ("ayu-dark", Appearance::Dark),
            ("ayu-light", Appearance::Light),
            ("dawnfox", Appearance::Light),
            ("duskfox", Appearance::Dark),
            ("nightfox", Appearance::Dark),
        ] {
            assert_eq!(
                find(&themes, id).map(|theme| theme.appearance),
                Some(appearance),
                "{id}"
            );
        }
    }

    #[test]
    fn settings_name_the_theme_and_a_bad_name_falls_back_with_a_warning() {
        let themes = example_themes();
        let id = |theme: Arc<Theme>| theme.id.to_string();
        assert_eq!(
            from_settings(&themes, None).map(id),
            Ok("cupel".to_string())
        );
        assert_eq!(
            from_settings(&themes, Some("ayu-light")).map(id),
            Ok("ayu-light".to_string())
        );
        let warning = from_settings(&themes, Some("dracula")).unwrap_err();
        assert!(warning.contains("\"dracula\""), "{warning}");
        assert!(warning.contains("using cupel"), "{warning}");
    }

    #[test]
    fn theme_files_join_the_registry_in_file_order() {
        use cupel_coding_agent::themes::FilePalette;

        let gray = Rgb(0x28, 0x28, 0x28);
        let light = Rgb(0xeb, 0xdb, 0xb2);
        let palette = FilePalette {
            bg: gray,
            fg: light,
            surface: gray,
            raised: gray,
            selection: gray,
            border: gray,
            muted: light,
            red: light,
            green: light,
            yellow: light,
            magenta: light,
            cyan: light,
            heading: Rgb(0xb8, 0xbb, 0x26),
            emphasis: light,
            link: light,
            reasoning_header: None,
        };
        let file = |id: &str, name: &str| ThemeFile {
            id: id.to_string(),
            name: name.to_string(),
            appearance: FileAppearance::Dark,
            palette,
            path: PathBuf::from(format!("/home/u/.cupel/themes/{id}.json")),
        };
        let themes = registry(&[
            file("gruvbox-dark", "Gruvbox Dark"),
            file("nightfox", "My Nightfox"),
        ]);

        // Only CUPEL is built in, both file themes are appended in input order.
        let ids: Vec<&str> = themes.iter().map(|theme| theme.id.as_ref()).collect();
        assert_eq!(ids, ["cupel", "gruvbox-dark", "nightfox"]);
        assert_eq!(themes[2].name, "My Nightfox");
        let gruvbox = &themes[1];
        assert_eq!(gruvbox.name, "Gruvbox Dark");
        assert_eq!(gruvbox.appearance, Appearance::Dark);
        assert_eq!(gruvbox.base.bg, Some(Color::Rgb(0x28, 0x28, 0x28)));
        assert_eq!(gruvbox.md_heading.fg, Some(Color::Rgb(184, 187, 38)));
        assert_eq!(
            gruvbox.file,
            Some(PathBuf::from("/home/u/.cupel/themes/gruvbox-dark.json"))
        );
        assert_eq!(themes[0].file, None);
    }

    #[test]
    fn palette_markdown_adjusts_editor_colors_for_contrast() {
        // Nightfox's values from Zed's theme file, text, syntax.title,
        // syntax.emphasis, syntax.link_text.
        let nightfox = find(&example_themes(), "nightfox").unwrap();
        assert_eq!(nightfox.base.fg, Some(Color::Rgb(0xd6, 0xd6, 0xd7)));
        assert_eq!(nightfox.md_heading.fg, Some(Color::Rgb(0x86, 0xab, 0xdc)));
        assert_eq!(nightfox.md_bold.fg, Some(Color::Rgb(208, 104, 129)));
        assert_eq!(nightfox.md_italic.fg, nightfox.md_bold.fg);
        assert_eq!(nightfox.md_link.fg, Some(Color::Rgb(0x86, 0xab, 0xdc)));
        // CUPEL sets no color here, so headings and emphasis keep the cell's.
        assert_eq!(CUPEL.md_heading.fg, None);
        assert_eq!(CUPEL.md_bold.fg, None);
        assert_eq!(CUPEL.md_italic.fg, None);
    }

    /// WCAG contrast ratio, 4.5 is the body text minimum.
    fn contrast(first: Option<Color>, second: Option<Color>) -> f64 {
        let rgb = |color: Option<Color>| match color {
            Some(Color::Rgb(red, green, blue)) => Rgb(red, green, blue),
            other => panic!("palette themes paint RGB colors, got {other:?}"),
        };
        cupel_coding_agent::themes::contrast(rgb(first), rgb(second))
    }

    #[test]
    fn palette_text_is_readable_on_every_surface() {
        for (role, style) in [
            ("answer badge", CUPEL.answer_label),
            ("reasoning headline", CUPEL.reasoning_header),
            ("selection", CUPEL.selected),
            ("search hit", CUPEL.scroll_marker),
        ] {
            assert!(style.fg.is_some(), "cupel: {role} needs a text color");
            assert_eq!(style.bg, None, "cupel: {role}");
            assert!(!style.add_modifier.contains(Modifier::REVERSED), "{role}");
        }
        for bg in [Color::Rgb(0, 0, 0), Color::Rgb(255, 255, 255)] {
            assert!(contrast(CUPEL.reasoning.fg, Some(bg)) >= 4.5);
            assert!(contrast(CUPEL.answer.fg, Some(bg)) >= 4.5);
        }
        for theme in example_themes() {
            assert_eq!(theme.answer.bg, None, "{}", theme.id);
            assert_eq!(theme.answer_label.bg, None, "{}", theme.id);
            assert_ne!(theme.task.bg, theme.base.bg, "{}", theme.id);
            assert_ne!(theme.task.bg, theme.md_code_block.bg, "{}", theme.id);
            for accent in [theme.md_heading, theme.md_bold, theme.md_italic] {
                for surface in [theme.task, theme.base.patch(theme.answer)] {
                    if surface.bg.is_none() {
                        continue;
                    }
                    assert!(
                        contrast(surface.patch(accent).fg, surface.bg) >= 4.5,
                        "{}",
                        theme.id
                    );
                }
            }
            for style in [theme.task, theme.md_code, theme.md_code_block] {
                assert!(
                    contrast(style.fg, style.bg) >= 4.5,
                    "{}: {style:?}",
                    theme.id
                );
            }
        }
        for theme in example_themes()
            .iter()
            .filter(|t| t.appearance != Appearance::Terminal)
        {
            assert_ne!(
                theme.reasoning_header.fg, CUPEL.reasoning_header.fg,
                "{}: reasoning_header should come from the palette",
                theme.id
            );
            assert_ne!(
                theme.reasoning_header.fg,
                Some(Color::Rgb(0x00, 0x75, 0x20)),
                "{}: reasoning_header should come from the palette",
                theme.id
            );
            for (role, style) in [
                ("md_quote", theme.md_quote),
                ("md_link_url", theme.md_link_url),
                ("md_rule", theme.md_rule),
            ] {
                assert_eq!(style.fg, theme.chrome.fg, "{}: {role}", theme.id);
                assert!(
                    !style.add_modifier.contains(Modifier::DIM),
                    "{}: {role} must not rely on terminal DIM",
                    theme.id
                );
            }
            assert_ne!(theme.popup.bg, theme.base.bg, "{}", theme.id);
            for (surface, ratio) in [
                ("background", contrast(theme.base.fg, theme.base.bg)),
                ("answer", contrast(theme.answer.fg, theme.base.bg)),
                (
                    "answer label",
                    contrast(theme.answer_label.fg, theme.base.bg),
                ),
                ("reasoning", contrast(theme.reasoning.fg, theme.base.bg)),
                (
                    "reasoning headline",
                    contrast(theme.reasoning_header.fg, theme.base.bg),
                ),
                ("user message", contrast(theme.task.fg, theme.task.bg)),
                ("live prompt", contrast(theme.prompt.fg, theme.base.bg)),
                ("submitted prompt", contrast(theme.prompt.fg, theme.task.bg)),
                (
                    "code block",
                    contrast(theme.md_code_block.fg, theme.md_code_block.bg),
                ),
                ("popup", contrast(theme.popup.fg, theme.popup.bg)),
                ("popup row", contrast(theme.popup_row.fg, theme.popup.bg)),
                (
                    "question option",
                    contrast(theme.popup_row.fg, theme.base.bg),
                ),
            ] {
                assert!(ratio >= 4.5, "{}: {surface} contrast {ratio:.2}", theme.id);
            }
        }
    }
}
