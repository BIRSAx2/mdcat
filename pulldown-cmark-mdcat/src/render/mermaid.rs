// Copyright Mouhieddine Sabir <me@mouhieddine.dev>

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

use anstyle::Style;
use merman::ascii::{
    AsciiRenderOptions, AsciiResourcePolicy, AsciiTrimPolicy, AsciiViewportPolicy,
    TerminalWidthProfile, MAX_ASCII_LAYOUT_WORK_UNITS_RESOURCE_LIMIT_ID,
};
#[cfg(feature = "svg")]
use merman::svg::export::{NativeFontContext, NativeFontLimits, NativeFontOptions, RasterOptions};
#[cfg(feature = "svg")]
use merman::svg::{
    DiagramTheme, DiagramThemeCompiler, RenderResult, SvgPipeline, SvgPostprocessContext,
    SvgPostprocessor, ThemePreset,
};
use merman::{AsciiRequest, OperationControl, RenderOutput, RenderRequest, Renderer};
#[cfg(feature = "svg")]
use merman::{PngRequest, SvgEnvironment, SvgRequest};

use crate::terminal::TerminalSize;
use crate::theme::MermaidPalette;

#[cfg(feature = "svg")]
use super::math::{png_dimensions, style_to_ratex_color};

pub(crate) struct MermaidImage {
    pub png: Vec<u8>,
    pub width_columns: u16,
    pub height_rows: u16,
}

/// Default raster upscale for diagram types not listed in [`raster_scale_for`].
///
/// The *only* size knob, deliberately: Mermaid diagram types are wildly inconsistent in how (or
/// whether) they read font-size config, so per-type config/CSS tuning turns into whack-a-mole. A
/// flat raster upscale leaves a diagram's own internal proportions alone and just makes the
/// whole image bigger, uniformly. Per-type overrides below exist only because a single scale
/// can't satisfy diagram types that need to move in opposite directions (e.g. class wants
/// bigger, mindmap wants smaller) — see the `project-mermaid-diagram-sizing` memory for the
/// visual-feedback history behind these specific numbers.
#[cfg(feature = "svg")]
const MERMAID_RASTER_SCALE_DEFAULT: f32 = 1.3;

/// Sniffs a Mermaid diagram's type from the first non-empty line of its source — the same
/// keyword Mermaid itself uses to detect diagram type.
#[cfg(feature = "svg")]
fn diagram_type(input: &str) -> &str {
    let first_line = input
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    first_line
        .trim()
        .split(|c: char| c.is_whitespace())
        .next()
        .unwrap_or("")
}

/// Picks a raster scale for a diagram type (see [`diagram_type`]).
#[cfg(feature = "svg")]
fn raster_scale_for(diagram_type: &str) -> f32 {
    match diagram_type {
        // Renders visibly smaller than other types even at the default scale.
        "classDiagram" => 1.6,
        "stateDiagram" | "stateDiagram-v2" => 1.55,
        "mindmap" => 1.5,
        "gitGraph" => 1.95,
        _ => MERMAID_RASTER_SCALE_DEFAULT,
    }
}

/// Convert a style's foreground color to a `#rrggbb` CSS color.
#[cfg(feature = "svg")]
fn style_to_css_hex(style: &Style) -> String {
    let color = style_to_ratex_color(style);
    format!(
        "#{:02x}{:02x}{:02x}",
        (color.r * 255.0).round().clamp(0.0, 255.0) as u8,
        (color.g * 255.0).round().clamp(0.0, 255.0) as u8,
        (color.b * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// Picks the merman theme preset matching a [`MermaidPalette`] choice.
///
/// `is_dark` disambiguates `Generic`, the only variant without a dedicated dark/light preset pair
/// of its own; every other variant already implies an appearance.
#[cfg(feature = "svg")]
fn base_preset_for(palette: MermaidPalette, is_dark: bool) -> ThemePreset {
    match palette {
        MermaidPalette::Generic if is_dark => ThemePreset::EditorDark,
        MermaidPalette::Generic => ThemePreset::EditorLight,
        MermaidPalette::OneDark => ThemePreset::OneDark,
        MermaidPalette::GruvboxDark => ThemePreset::GruvboxDark,
        MermaidPalette::GruvboxLight => ThemePreset::GruvboxLight,
        MermaidPalette::AyuDark => ThemePreset::AyuDark,
        MermaidPalette::AyuLight => ThemePreset::AyuLight,
    }
}

/// Compiles the host theme for rendering a Mermaid diagram.
///
/// The base colors come from the merman preset [`base_preset_for`] picks for the theme's
/// [`MermaidPalette`] (contrast-paired fill/text/border colors).  Three values are overridden on the
/// preset's exported recipe:
///
/// - `line` (and the Mermaid-compatibility `lineColor` variable derived from it), so arrows and
///   connectors follow the terminal theme's `mermaid` style;
/// - the canvas base, which becomes transparent so diagrams blend into the terminal background
///   instead of painting an opaque rectangle behind themselves.
///
/// The preset recipe is exported as JSON and patched before compiling, so the overrides stay
/// limited to the three documented keys instead of re-listing every role of a preset whose catalog
/// grows between merman releases.
#[cfg(feature = "svg")]
fn host_diagram_theme(
    mermaid_style: &Style,
    is_dark: bool,
    mermaid_palette: MermaidPalette,
) -> Option<DiagramTheme> {
    let accent = style_to_css_hex(mermaid_style);
    if let Some(theme) = cached_theme(&accent, is_dark, mermaid_palette) {
        return Some(theme);
    }

    let compiler = DiagramThemeCompiler::new();
    let recipe = compiler
        .export_preset(base_preset_for(mermaid_palette, is_dark))
        .ok()?;
    let mut recipe = serde_json::to_value(recipe).ok()?;
    recipe["design"]["tokens"]["line"]["value"] = serde_json::json!(accent);
    recipe["design"]["mermaid"]["variables"]["lineColor"] = serde_json::json!(accent);
    recipe["design"]["canvas"]["base"] = serde_json::json!("transparent");
    let recipe = serde_json::from_value(recipe).ok()?;
    let theme = compiler.compile_recipe(recipe).ok()?;

    if let Ok(mut cache) = theme_cache().lock() {
        cache.push(CachedTheme {
            accent,
            is_dark,
            palette: mermaid_palette,
            theme: theme.clone(),
        });
    }
    Some(theme)
}

/// A theme already compiled for one accent color, appearance, and palette.
///
/// Compiling a theme is pure but not free, and a document with many diagrams would otherwise
/// repeat it for every fence.
#[cfg(feature = "svg")]
struct CachedTheme {
    accent: String,
    is_dark: bool,
    palette: MermaidPalette,
    theme: DiagramTheme,
}

#[cfg(feature = "svg")]
fn theme_cache() -> &'static std::sync::Mutex<Vec<CachedTheme>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CachedTheme>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(feature = "svg")]
fn cached_theme(accent: &str, is_dark: bool, palette: MermaidPalette) -> Option<DiagramTheme> {
    let cache = theme_cache().lock().ok()?;
    cache
        .iter()
        .find(|cached| {
            cached.accent == accent && cached.is_dark == is_dark && cached.palette == palette
        })
        .map(|cached| cached.theme.clone())
}

/// Rewrites the few colors merman still hardcodes in diagram output, so every diagram follows the
/// terminal theme's `mermaid` accent instead of a fixed black/grey.
///
/// The rewrite happens on the SVG that merman feeds to its own rasterizer, so it also covers
/// diagrams whose axis or connectors are emitted outside the theme system (timeline, journey, ...).
#[cfg(feature = "svg")]
struct MermaidThemeFixups {
    accent: String,
}

#[cfg(feature = "svg")]
impl SvgPostprocessor for MermaidThemeFixups {
    fn name(&self) -> &'static str {
        "mdcat-mermaid-theme-fixups"
    }

    fn process<'a>(
        &self,
        svg: std::borrow::Cow<'a, str>,
        _context: &SvgPostprocessContext<'_>,
    ) -> RenderResult<std::borrow::Cow<'a, str>> {
        let fixed = fix_hardcoded_strokes(&svg, &self.accent);
        let fixed = fix_negative_stroke_widths(&fixed);
        let fixed = fix_line_wrapper_stroke(&fixed, &self.accent);
        let fixed = fix_unstyled_arrowhead_marker(&fixed, &self.accent);
        if fixed == svg {
            Ok(svg)
        } else {
            Ok(std::borrow::Cow::Owned(fixed))
        }
    }
}

/// Clamps negative `stroke-width` CSS values to a small positive minimum.
#[cfg(feature = "svg")]
fn fix_negative_stroke_widths(svg: &str) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(idx) = rest.find("stroke-width:-") {
        out.push_str(&rest[..idx]);
        out.push_str("stroke-width:1");
        let after = &rest[idx + "stroke-width:-".len()..];
        let end = after
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Replaces the value of every CSS declaration matching `prefix` (which must include the property
/// name and colon) with `new_value`.
#[cfg(feature = "svg")]
fn replace_css_value(svg: &str, prefix: &str, new_value: &str) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        out.push_str(prefix);
        out.push_str(new_value);
        let after = &rest[idx + prefix.len()..];
        let end = after.find([';', '}']).unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Retints hardcoded black `stroke="..."` presentation attributes to the theme accent color.
#[cfg(feature = "svg")]
fn fix_hardcoded_strokes(svg: &str, accent: &str) -> String {
    let svg = svg.replace("stroke=\"black\"", &format!("stroke=\"{accent}\""));
    svg.replace("stroke=\"#000\"", &format!("stroke=\"{accent}\""))
}

/// Retints timeline's axis/connector lines to the theme accent color.
#[cfg(feature = "svg")]
fn fix_line_wrapper_stroke(svg: &str, accent: &str) -> String {
    replace_css_value(svg, ".lineWrapper line{stroke:", accent)
}

/// Fills in the theme accent color for diagram types whose arrowhead marker has no CSS rule
/// targeting it, so it otherwise renders with SVG's default black fill.
#[cfg(feature = "svg")]
fn fix_unstyled_arrowhead_marker(svg: &str, accent: &str) -> String {
    const MARKER: &str = "<marker id=\"merman-arrowhead\"";
    let Some(marker_idx) = svg.find(MARKER) else {
        return svg.to_string();
    };
    let Some(path_rel_idx) = svg[marker_idx..].find("<path ") else {
        return svg.to_string();
    };
    let insert_at = marker_idx + path_rel_idx + "<path ".len();
    let mut out = String::with_capacity(svg.len() + accent.len() + 10);
    out.push_str(&svg[..insert_at]);
    out.push_str(&format!("fill=\"{accent}\" "));
    out.push_str(&svg[insert_at..]);
    out
}

/// The process-wide Mermaid renderer; parsing and presentation engines are reusable.
fn renderer() -> &'static Renderer {
    static RENDERER: std::sync::OnceLock<Renderer> = std::sync::OnceLock::new();
    RENDERER.get_or_init(Renderer::new)
}

/// Loads the resolved system font files once and shares them between every Mermaid image.
///
/// Using `fontdb` metadata discovery avoids reading and hashing >2 GiB of font files via
/// `merman-export`'s full directory scan, while still providing sans-serif, serif, monospace,
/// CJK, and emoji coverage.
#[cfg(feature = "svg")]
fn system_font_context(control: &OperationControl) -> Option<NativeFontContext> {
    static CONTEXT: std::sync::OnceLock<Option<NativeFontContext>> = std::sync::OnceLock::new();
    CONTEXT
        .get_or_init(|| {
            let files = crate::resources::svg::system_font_files();
            let limits = NativeFontLimits {
                max_bytes: 512 * 1024 * 1024,
                max_system_scan_bytes: 8 * 1024 * 1024 * 1024,
                ..NativeFontLimits::default()
            };
            let mut options = NativeFontOptions::default().with_limits(limits);
            if files.is_empty() {
                options = options.with_system_fonts(true);
            } else {
                for path in files {
                    options = options.with_font_file(path);
                }
            }
            options.load(control).ok()
        })
        .clone()
}

/// Render a Mermaid diagram to a PNG image.
///
/// Returns `None` if the diagram can't be parsed or laid out.
#[cfg(feature = "svg")]
pub(crate) fn render_mermaid_png(
    input: &str,
    terminal_size: &TerminalSize,
    mermaid_style: &Style,
    is_dark: bool,
    mermaid_palette: MermaidPalette,
) -> Option<MermaidImage> {
    let diagram_type = diagram_type(input);
    let theme = host_diagram_theme(mermaid_style, is_dark, mermaid_palette)?;
    let control = OperationControl::new();
    // Layout with the same system font metrics that paint the image; the deterministic metrics
    // used for plain SVG are narrower than most real fonts and clip labels inside their nodes.
    let font_context = system_font_context(&control)?;
    let environment = SvgEnvironment::deterministic()
        .with_native_font_context(font_context)
        .ok()?;
    let pipeline = SvgPipeline::resvg_safe().with_postprocessor(MermaidThemeFixups {
        accent: style_to_css_hex(mermaid_style),
    });
    let request = PngRequest {
        svg: SvgRequest {
            environment,
            pipeline: Some(pipeline),
            ..SvgRequest::default()
        },
        options: RasterOptions::default().with_scale(raster_scale_for(diagram_type)),
    };
    let output = renderer()
        .render(RenderRequest::png(input, control, request).with_theme(theme))
        .ok()?;
    let RenderOutput::Png(Some(raster)) = output else {
        return None;
    };
    let png = raster.bytes().to_vec();
    let (px_w, px_h) = png_dimensions(&png);
    let (width_columns, height_rows) = match terminal_size.cell {
        Some(cell) => (
            ((px_w as f32 / cell.x as f32).ceil() as u16).max(1),
            ((px_h as f32 / cell.y as f32).ceil() as u16).max(1),
        ),
        None => (1, 1),
    };
    Some(MermaidImage {
        png,
        width_columns,
        height_rows,
    })
}

/// Render a Mermaid diagram to a PNG image.
///
/// Mermaid image rendering needs merman's SVG and native-font stack, which is only compiled with
/// mdcat's `svg` feature; without it diagrams fall back to the Unicode renderer.
#[cfg(not(feature = "svg"))]
pub(crate) fn render_mermaid_png(
    _input: &str,
    _terminal_size: &TerminalSize,
    _mermaid_style: &Style,
    _is_dark: bool,
    _mermaid_palette: MermaidPalette,
) -> Option<MermaidImage> {
    None
}

/// Returns `true` if `locale` specifies a Chinese, Japanese, or Korean language tag.
fn is_cjk_locale(locale: &str) -> bool {
    let lang = locale.split(['_', '-', '.', '@']).next().unwrap_or("");
    lang.eq_ignore_ascii_case("zh")
        || lang.eq_ignore_ascii_case("ja")
        || lang.eq_ignore_ascii_case("ko")
}

/// Picks `TerminalWidthProfile::Cjk` when the active locale (`LC_ALL`, `LC_CTYPE`, `LANG`) is
/// CJK, so ambiguous-width box-drawing glyphs fall back to single-column ASCII structure.
fn terminal_width_profile() -> TerminalWidthProfile {
    let active = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty()));
    match active.as_deref() {
        Some(locale) if is_cjk_locale(locale) => TerminalWidthProfile::Cjk,
        _ => TerminalWidthProfile::Unicode,
    }
}

/// Render a Mermaid diagram as Unicode text, for terminals without image support.
///
/// Returns `None` if the diagram can't be parsed/laid out.
pub(crate) fn render_mermaid_text(input: &str) -> Option<String> {
    render_mermaid_text_with_profile(input, terminal_width_profile())
}

fn render_mermaid_text_with_profile(input: &str, profile: TerminalWidthProfile) -> Option<String> {
    // Real documents sometimes have diagrams slightly over the default interactive work budget
    // (state diagrams with many transitions, for example); still keep a bound, but a generous one.
    let mut resources = AsciiResourcePolicy::default();
    resources
        .apply_override(MAX_ASCII_LAYOUT_WORK_UNITS_RESOURCE_LIMIT_ID, 8_000_000)
        .ok()?;
    let request = AsciiRequest {
        options: AsciiRenderOptions::unicode().with_terminal_width_profile(profile),
        resources,
        // Diagrams pad every line to the grid width; trailing blanks only cost terminal width.
        viewport: AsciiViewportPolicy::unrestricted().trim(AsciiTrimPolicy::TrimTrailingSpaces),
    };
    let output = renderer()
        .render(RenderRequest::ascii(
            input,
            OperationControl::new(),
            request,
        ))
        .ok()?;
    let RenderOutput::Ascii(Some(ascii)) = output else {
        return None;
    };
    Some(ascii.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yellow() -> Style {
        Style::new().fg_color(Some(anstyle::AnsiColor::Yellow.into()))
    }

    #[test]
    #[cfg(feature = "svg")]
    fn render_png_simple_flowchart() {
        let terminal_size = crate::terminal::TerminalSize {
            columns: 80,
            rows: 24,
            pixels: Some(crate::terminal::PixelSize { x: 800, y: 480 }),
            cell: Some(crate::terminal::PixelSize { x: 10, y: 20 }),
        };
        let img = render_mermaid_png(
            "flowchart TD\nA[Start] --> B[Done]",
            &terminal_size,
            &yellow(),
            true,
            MermaidPalette::Generic,
        );
        assert!(img.is_some());
        let img = img.unwrap();
        assert!(img.png.len() > 100);
        assert_eq!(&img.png[1..4], b"PNG");
        assert!(img.width_columns > 0);
        assert!(img.height_rows > 0);
    }

    #[test]
    fn render_png_invalid_diagram_returns_none() {
        let terminal_size = crate::terminal::TerminalSize::default();
        assert!(render_mermaid_png(
            "not a mermaid diagram at all {{{",
            &terminal_size,
            &yellow(),
            true,
            MermaidPalette::Generic,
        )
        .is_none());
    }

    #[test]
    #[cfg(feature = "svg")]
    fn style_to_css_hex_converts_rgb() {
        let style = Style::new().fg_color(Some(anstyle::RgbColor(0x1a, 0x2b, 0x3c).into()));
        assert_eq!(style_to_css_hex(&style), "#1a2b3c");
    }

    #[test]
    fn render_text_simple_flowchart() {
        let text = render_mermaid_text("flowchart TD\nA[Start] --> B[Done]");
        assert!(text.is_some());
        assert!(!text.unwrap().is_empty());
    }

    #[test]
    fn render_text_invalid_diagram_returns_none() {
        assert!(render_mermaid_text("not a mermaid diagram at all {{{").is_none());
    }

    /// Renders `input` with the Unicode width profile, independent of the ambient locale.
    fn rendered_text(input: &str) -> String {
        render_mermaid_text_with_profile(input, TerminalWidthProfile::Unicode)
            .expect("diagram should render")
    }

    /// Width of `line` as a terminal counts it under `profile`.
    fn display_width(line: &str, profile: TerminalWidthProfile) -> usize {
        let line = line.trim_end();
        if let TerminalWidthProfile::Unicode = profile {
            textwrap::core::display_width(line)
        } else {
            line.chars()
                .map(|ch| unicode_width::UnicodeWidthChar::width_cjk(ch).unwrap_or(0))
                .sum()
        }
    }

    /// Asserts that the box containing `label` is as wide as the line the label is on.
    ///
    /// Box borders and labels are drawn by the same grid, so any disagreement means the renderer
    /// counted a character differently than the terminal will: too narrow for box-drawing
    /// characters in a CJK locale, or too narrow for wide (CJK, emoji) characters everywhere.
    fn assert_box_is_aligned(text: &str, label: &str, profile: TerminalWidthProfile) {
        let lines: Vec<&str> = text.lines().collect();
        for (label_line, line) in lines.iter().enumerate() {
            if !line.contains(label) {
                continue;
            }
            let top_line = lines[..=label_line]
                .iter()
                .rposition(|line| line.contains('\u{250c}') || line.contains("+--"))
                .unwrap_or_else(|| panic!("no box top border above {label:?}:\n{text}"));
            assert_eq!(
                display_width(lines[top_line], profile),
                display_width(line, profile),
                "box around {label:?} is misaligned:\n{text}"
            );
        }
    }

    #[test]
    fn render_text_supports_state_diagrams() {
        // merman 0.7's Unicode renderer only handled flowcharts, sequences, class and ER
        // diagrams; 0.11 also renders state, gantt, journey, mindmap, timeline, pie, ... .
        let text = rendered_text(
            "stateDiagram-v2\n    [*] --> 空闲\n    空闲 --> 运行中 : 启动\n    运行中 --> [*]",
        );
        assert!(text.contains("空闲"), "{text}");
        assert!(text.contains("运行中"), "{text}");
        assert!(!text.starts_with("stateDiagram"), "{text}");
    }

    #[test]
    fn is_cjk_locale_recognizes_zh_ja_ko() {
        for locale in ["zh_CN.UTF-8", "zh-Hans", "ja_JP.UTF-8", "ko_KR.UTF-8", "ZH"] {
            assert!(is_cjk_locale(locale), "{locale}");
        }
        for locale in ["en_US.UTF-8", "C", "POSIX", "de_DE.UTF-8", ""] {
            assert!(!is_cjk_locale(locale), "{locale}");
        }
    }

    #[test]
    fn cjk_width_profile_uses_single_cell_ascii_borders() {
        let text = render_mermaid_text_with_profile(
            "flowchart TD\n    A[开始] --> B[结束]",
            TerminalWidthProfile::Cjk,
        )
        .expect("diagram should render");
        assert!(text.contains("开始"), "{text}");
        assert!(text.contains("结束"), "{text}");
        assert!(text.contains("+------+"), "{text}");
        assert!(!text.contains('┌'), "{text}");
    }

    #[test]
    fn render_text_cjk_labels_keep_boxes_aligned() {
        let text = rendered_text(
            "flowchart TD\n    A[开始] --> B{是否继续?}\n    B -->|是| C[执行任务]\n    B -->|否| D[结束]",
        );
        for label in ["开始", "执行任务", "结束"] {
            assert_box_is_aligned(&text, label, TerminalWidthProfile::Unicode);
        }
    }

    #[test]
    fn render_text_mixed_width_labels_keep_boxes_aligned() {
        let text = rendered_text("flowchart TD\n    A[开始 Start 完成] --> B[Done]");
        assert_box_is_aligned(&text, "开始 Start", TerminalWidthProfile::Unicode);
        assert_box_is_aligned(&text, "Done", TerminalWidthProfile::Unicode);
    }

    #[test]
    fn render_text_wide_emoji_labels_keep_boxes_aligned() {
        let text = rendered_text("flowchart TD\n    A[开始 🚀] --> B[完成]");
        assert_box_is_aligned(&text, "开始 🚀", TerminalWidthProfile::Unicode);
    }

    #[test]
    fn render_text_cjk_sequence_keeps_participant_boxes_aligned() {
        let text = rendered_text(
            "sequenceDiagram\n    participant 用户\n    participant 服务器\n    用户->>服务器: 发送请求\n    服务器-->>用户: 返回结果",
        );
        for label in ["用户", "服务器"] {
            assert_box_is_aligned(&text, label, TerminalWidthProfile::Unicode);
        }
        assert!(text.contains("发送请求"));
        assert!(text.contains("返回结果"));
    }

    #[test]
    fn render_text_ambiguous_width_labels_keep_boxes_aligned() {
        // `·` and `…` are East Asian ambiguous-width: one column in a normal terminal, two in a
        // CJK locale, so the diagram must stay aligned under both width profiles.
        let input = "flowchart TD\n    A[开始 · 测试 … 完成] --> B[结束]";
        for profile in [TerminalWidthProfile::Unicode, TerminalWidthProfile::Cjk] {
            let text =
                render_mermaid_text_with_profile(input, profile).expect("diagram should render");
            assert_box_is_aligned(&text, "开始 · 测试 … 完成", profile);
        }
    }

    #[test]
    fn terminal_width_profile_follows_the_locale_precedence() {
        let profile = |lc_all: Option<&str>, lc_ctype: Option<&str>, lang: Option<&str>| {
            temp_env::with_vars(
                [("LC_ALL", lc_all), ("LC_CTYPE", lc_ctype), ("LANG", lang)],
                terminal_width_profile,
            )
        };

        assert_eq!(
            profile(
                Some("zh_CN.UTF-8"),
                Some("en_US.UTF-8"),
                Some("en_US.UTF-8")
            ),
            TerminalWidthProfile::Cjk
        );
        assert_eq!(
            profile(None, Some("zh_CN.UTF-8"), Some("en_US.UTF-8")),
            TerminalWidthProfile::Cjk
        );
        assert_eq!(
            profile(None, None, Some("ja_JP.UTF-8")),
            TerminalWidthProfile::Cjk
        );
        // `LC_ALL` wins over `LC_CTYPE` and `LANG`.
        assert_eq!(
            profile(
                Some("en_US.UTF-8"),
                Some("zh_CN.UTF-8"),
                Some("zh_CN.UTF-8")
            ),
            TerminalWidthProfile::Unicode
        );
        // Empty values are ignored rather than treated as a locale.
        assert_eq!(
            profile(Some(""), Some(""), Some("ko_KR.UTF-8")),
            TerminalWidthProfile::Cjk
        );
        assert_eq!(profile(None, None, None), TerminalWidthProfile::Unicode);
    }
}
