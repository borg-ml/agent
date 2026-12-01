use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color as SyntectColor, Theme, ThemeSet};
use syntect::parsing::{SyntaxDefinition, SyntaxReference, SyntaxSet};
use unicode_width::UnicodeWidthStr;

const SPLIT_DIFF_MIN_WIDTH: usize = 120;
const CODE_GUTTER_WIDTH: usize = 5;
const DIFF_NUMBER_WIDTH: usize = 4;
const INLINE_DIFF_PREVIEW_ROWS: usize = 18;
pub(crate) const DIFF_ADDED_BG: Color = Color::Rgb(25, 57, 39);
pub(crate) const DIFF_REMOVED_BG: Color = Color::Rgb(67, 31, 34);
const TOML_SYNTAX: &str = r#"%YAML 1.2
---
name: TOML
file_extensions: [toml, tml]
scope: source.toml
contexts:
  main:
    - match: '#.*$'
      scope: comment.line.number-sign.toml
    - match: '^\s*(\[+)([^\]]+)(\]+)'
      captures:
        1: punctuation.section.brackets.begin.toml
        2: entity.name.section.toml
        3: punctuation.section.brackets.end.toml
    - match: '^\s*([A-Za-z0-9_.-]+)\s*(=)'
      captures:
        1: meta.mapping.key.toml
        2: punctuation.separator.key-value.toml
    - match: '"'
      scope: punctuation.definition.string.begin.toml
      push: double-quoted-string
    - match: "'"
      scope: punctuation.definition.string.begin.toml
      push: single-quoted-string
    - match: '\b(?:true|false)\b'
      scope: constant.language.boolean.toml
    - match: '[-+]?\b(?:0x[0-9A-Fa-f_]+|0o[0-7_]+|0b[01_]+|[0-9][0-9_.eE+-]*)\b'
      scope: constant.numeric.toml
  double-quoted-string:
    - meta_scope: string.quoted.double.toml
    - match: '\\.'
      scope: constant.character.escape.toml
    - match: '"'
      scope: punctuation.definition.string.end.toml
      pop: true
  single-quoted-string:
    - meta_scope: string.quoted.single.toml
    - match: "'"
      scope: punctuation.definition.string.end.toml
      pop: true
"#;

pub(super) fn code_block_lines(language: &str, source: &str, width: usize) -> Vec<Line<'static>> {
    let language = language
        .split_ascii_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|character: char| matches!(character, '{' | '}' | '.'))
        .to_ascii_lowercase();
    let (language, source_language) = language
        .split_once(':')
        .map_or((language.as_str(), None), |(kind, source)| {
            (kind, Some(source))
        });
    match language {
        "diff" | "patch" | "udiff" => diff_lines(source, width, source_language),
        "diagnostic" | "diagnostics" | "lsp" => diagnostic_lines(source, width),
        "reasoning" => reasoning_lines(source, width),
        "command" => plain_lines(source, width),
        "subagent" => colored_plain_lines(source, width, super::SUBAGENT_PURPLE),
        // Code blocks wrap rather than clip. A clipped row replaces the rest
        // of the line with an ellipsis, and that ellipsis is all any copy can
        // ever recover: neither this TUI's selection nor the terminal's own
        // selection can read bytes that were never drawn. Wrapping is what
        // keeps a command in the transcript copyable verbatim.
        _ => syntax_lines(language, source, width, true),
    }
}

pub(super) fn is_diff_view(language: &str) -> bool {
    matches!(language.split(':').next(), Some("diff" | "patch" | "udiff"))
}

pub(super) fn tool_body_lines(
    language: &str,
    source: &str,
    width: usize,
    prefix: &str,
) -> Vec<Line<'static>> {
    let prefix_width = UnicodeWidthStr::width(prefix);
    let content_width = width.saturating_sub(prefix_width).max(1);
    let is_diff = is_diff_view(language);
    let (mut lines, mut hidden) = if is_diff {
        // Highlighting a whole command's diff output only to keep its first
        // rows made the first render of a busy agent take seconds.
        let mut take = INLINE_DIFF_PREVIEW_ROWS + 1;
        loop {
            let end = source
                .match_indices('\n')
                .nth(take - 1)
                .map_or(source.len(), |(index, _)| index + 1);
            let lines = code_block_lines(language, &source[..end], content_width);
            if lines.len() > INLINE_DIFF_PREVIEW_ROWS || end == source.len() {
                break (lines, source[end..].lines().count());
            }
            take *= 2;
        }
    } else {
        let lines = match language {
            "json" => json_tree_lines(source, content_width)
                .unwrap_or_else(|| code_block_lines(language, source, content_width)),
            "text" => plain_lines(source, content_width),
            _ => code_block_lines(language, source, content_width),
        };
        (lines, 0)
    };
    if lines.len() > INLINE_DIFF_PREVIEW_ROWS && is_diff {
        hidden += lines.len() - INLINE_DIFF_PREVIEW_ROWS;
        lines.truncate(INLINE_DIFF_PREVIEW_ROWS);
    }
    let mut lines: Vec<_> = lines
        .into_iter()
        .map(|mut line| {
            line.spans.insert(
                0,
                Span::styled(prefix.to_string(), Style::default().fg(Color::DarkGray)),
            );
            line
        })
        .collect();
    if hidden > 0 {
        lines.push(Line::from(vec![
            Span::styled(prefix.to_string(), Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("… {hidden} more lines"),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    lines
}

pub(super) fn tool_detail_lines(
    language: &str,
    source: &str,
    width: usize,
    prefix: &str,
    expanded_diff_gutter: bool,
) -> Vec<Line<'static>> {
    let (language, source_language) = language
        .split_once(":")
        .map_or((language, None), |(kind, source)| (kind, Some(source)));
    let compact_diff = !expanded_diff_gutter && is_diff_view(language);
    let prefix = if compact_diff { "  " } else { prefix };
    let content_width = width.saturating_sub(UnicodeWidthStr::width(prefix)).max(1);
    let lines = match language {
        "diff" | "patch" | "udiff" => {
            unified_diff_lines(source, content_width, source_language, true, compact_diff)
        }
        "command" | "text" => plain_lines(source, content_width),
        "json" => json_tree_lines(source, content_width)
            .unwrap_or_else(|| syntax_lines(language, source, content_width, true)),
        "reasoning" => reasoning_lines(source, content_width),
        "subagent" => plain_lines(source, content_width)
            .into_iter()
            .map(|mut line| {
                for span in &mut line.spans {
                    span.style = span.style.fg(super::SUBAGENT_PURPLE);
                }
                line
            })
            .collect(),
        _ => syntax_lines(language, source, content_width, true),
    };
    lines
        .into_iter()
        .map(|mut line| {
            line.spans.insert(
                0,
                Span::styled(prefix.to_string(), Style::default().fg(Color::DarkGray)),
            );
            line
        })
        .collect()
}

/// The wrapped output for the part of a reasoning block that can no longer
/// change.
struct ReasoningWrap {
    width: usize,
    /// The completed-line prefix these lines cover, byte for byte.
    covered: String,
    lines: Vec<Line<'static>>,
    /// A blank line arrived after the last rendered paragraph; emit one blank
    /// separator line before the next non-empty line, never at the top or end.
    pending_blank: bool,
}

thread_local! {
    /// One block's worth, reused across the frames that redraw it.
    ///
    /// Measured at about 21.5 microseconds a line to parse and wrap, against a
    /// few to copy, and the loop redraws the whole block every frame. Reusing
    /// the finished lines turns the cost of a frame from the length of the
    /// block into the length of what arrived since the last one.
    static REASONING_WRAP: RefCell<Option<ReasoningWrap>> = const { RefCell::new(None) };
}

fn reasoning_lines(source: &str, width: usize) -> Vec<Line<'static>> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        REASONING_WRAP.with(|cell| *cell.borrow_mut() = None);
        return vec![Line::default()];
    }
    if bold_reasoning_thoughts(trimmed).is_some() {
        // The bold markers pair across the whole source, so the parse is one
        // unit and none of it is stable to reuse between frames: a trailing
        // `**` turns a plain line into a bold one. Nothing to do but redo it.
        REASONING_WRAP.with(|cell| *cell.borrow_mut() = None);
        let mut lines = Vec::new();
        let mut pending_blank = false;
        append_reasoning_lines(source.lines(), width, &mut lines, &mut pending_blank);
        return if lines.is_empty() {
            vec![Line::default()]
        } else {
            lines
        };
    }
    incremental_reasoning_lines(source, width)
}

fn incremental_reasoning_lines(source: &str, width: usize) -> Vec<Line<'static>> {
    // Up to the last newline is a line that has been terminated, and a
    // terminated line can never change again - so its wrap is reusable exactly,
    // not approximately. The remainder is still being written and is redone
    // every frame.
    let completed = match source.rfind('\n') {
        Some(end) => &source[..=end],
        None => "",
    };
    let reusable = REASONING_WRAP
        .with(|cell| cell.borrow_mut().take())
        .filter(|wrap| wrap.width == width && completed.starts_with(&wrap.covered));
    let (covered, mut lines, mut pending_blank) = reusable.map_or_else(
        || (String::new(), Vec::new(), false),
        |wrap| (wrap.covered, wrap.lines, wrap.pending_blank),
    );
    if completed.len() > covered.len() {
        append_reasoning_lines(
            completed[covered.len()..].lines(),
            width,
            &mut lines,
            &mut pending_blank,
        );
    }
    // Only the completed prefix is kept. The line still being written is
    // wrapped into the returned lines but never into the cache: caching it
    // would append it again on the next frame, and it is the one line whose
    // content can still change.
    let cacheable = lines.clone();
    let cacheable_pending_blank = pending_blank;
    let tail = &source[completed.len()..];
    if !tail.trim().is_empty() {
        append_reasoning_lines(tail.lines(), width, &mut lines, &mut pending_blank);
    }
    if lines.is_empty() {
        return vec![Line::default()];
    }
    REASONING_WRAP.with(|cell| {
        *cell.borrow_mut() = Some(ReasoningWrap {
            width,
            covered: completed.to_string(),
            lines: cacheable,
            pending_blank: cacheable_pending_blank,
        });
    });
    lines
}

/// Pure line-by-line wrapping that preserves a single blank separator line
/// between paragraphs while ignoring leading, trailing, or repeated blank lines.
fn append_reasoning_lines<'a>(
    raw_lines: impl Iterator<Item = &'a str>,
    width: usize,
    out: &mut Vec<Line<'static>>,
    pending_blank: &mut bool,
) {
    let style = Style::default()
        .fg(Color::Gray)
        .add_modifier(Modifier::ITALIC);
    let width = width.max(1);
    for raw_line in raw_lines {
        let line = raw_line.trim();
        if line.is_empty() {
            if !out.is_empty() {
                *pending_blank = true;
            }
            continue;
        }
        let line = line.replace("**", "");
        let line = line
            .strip_prefix("• ")
            .or_else(|| line.strip_prefix("- "))
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line.as_str())
            .trim();
        if line.is_empty() {
            continue;
        }
        if std::mem::take(pending_blank) {
            out.push(Line::default());
        }
        out.extend(
            super::wrap_display(line, width)
                .into_iter()
                .map(|wrapped| Line::from(Span::styled(wrapped, style))),
        );
    }
}

fn bold_reasoning_thoughts(mut source: &str) -> Option<Vec<&str>> {
    let mut thoughts = Vec::new();
    loop {
        source = source.trim_start();
        let body = source.strip_prefix("**")?;
        if let Some(end) = body.find("**") {
            let thought = body[..end].trim();
            if thought.is_empty() {
                return None;
            }
            thoughts.push(thought);
            source = &body[end + 2..];
            if source.trim().is_empty() {
                return Some(thoughts);
            }
        } else {
            let thought = body.trim();
            if thought.is_empty() {
                return None;
            }
            thoughts.push(thought);
            return Some(thoughts);
        }
    }
}

/// Tool inputs and results are JSON, which reads poorly as source: strings
/// carry their newlines as `\\n` escapes and every value sits inside quotes and
/// braces. Show the data instead, as an indented key/value outline with each
/// string's real line breaks. `None` when the text is not (yet) complete JSON.
fn json_tree_lines(source: &str, width: usize) -> Option<Vec<Line<'static>>> {
    let value = serde_json::from_str::<serde_json::Value>(source.trim()).ok()?;
    let mut lines = Vec::new();
    json_entry(None, &value, 0, width.max(8), &mut lines);
    Some(lines)
}

fn json_entry(
    label: Option<&str>,
    value: &serde_json::Value,
    indent: usize,
    width: usize,
    out: &mut Vec<Line<'static>>,
) {
    use serde_json::Value;
    let pad = " ".repeat(indent);
    let key_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);
    let label_spans = |label: &str, colon: &str| {
        vec![
            Span::styled(label.to_string(), key_style),
            Span::styled(colon.to_string(), dim),
        ]
    };
    let (text, color) = match value {
        Value::Object(map) if !map.is_empty() => {
            let mut child_indent = indent;
            if let Some(label) = label {
                let mut spans = vec![Span::raw(pad)];
                spans.extend(label_spans(label, ":"));
                out.push(Line::from(spans));
                child_indent += 2;
            }
            for (key, child) in map {
                json_entry(Some(key), child, child_indent, width, out);
            }
            return;
        }
        Value::Array(items) if !items.is_empty() => {
            let mut child_indent = indent;
            if let Some(label) = label {
                let mut spans = vec![Span::raw(pad)];
                spans.extend(label_spans(label, ":"));
                out.push(Line::from(spans));
                child_indent += 2;
            }
            for item in items {
                let mut rows = Vec::new();
                json_entry(None, item, child_indent + 2, width, &mut rows);
                if let Some(first) = rows.first_mut() {
                    first.spans[0] = Span::styled(format!("{}- ", " ".repeat(child_indent)), dim);
                }
                out.extend(rows);
            }
            return;
        }
        Value::Object(_) => ("{}".to_string(), Color::DarkGray),
        Value::Array(_) => ("[]".to_string(), Color::DarkGray),
        Value::Null => ("null".to_string(), Color::DarkGray),
        Value::Bool(flag) => (flag.to_string(), Color::Yellow),
        Value::Number(number) => (number.to_string(), Color::Yellow),
        Value::String(text) if text.is_empty() => ("\"\"".to_string(), Color::DarkGray),
        Value::String(text) => (text.replace('\r', "").replace('\t', "    "), Color::White),
    };
    let value_style = Style::default().fg(color);
    let label_width = label.map_or(0, |label| UnicodeWidthStr::width(label) + 2);
    if !text.contains('\n') && indent + label_width + UnicodeWidthStr::width(text.as_str()) <= width
    {
        let mut spans = vec![Span::raw(pad)];
        if let Some(label) = label {
            spans.extend(label_spans(label, ": "));
        }
        spans.push(Span::styled(text, value_style));
        out.push(Line::from(spans));
        return;
    }
    // Too long for one row, or several lines: the value gets its own indented
    // block under the key so every row of it lines up.
    let text_indent = if let Some(label) = label {
        let mut spans = vec![Span::raw(pad)];
        spans.extend(label_spans(label, ":"));
        out.push(Line::from(spans));
        indent + 2
    } else {
        indent
    };
    let available = width.saturating_sub(text_indent).max(1);
    for line in text.lines() {
        let rows = if line.is_empty() {
            vec![String::new()]
        } else {
            super::wrap_display(line, available)
        };
        for row in rows {
            out.push(Line::from(vec![
                Span::raw(" ".repeat(text_indent)),
                Span::styled(row, value_style),
            ]));
        }
    }
}

fn plain_lines(source: &str, width: usize) -> Vec<Line<'static>> {
    source
        .lines()
        .flat_map(|line| super::wrap_display(line, width.max(1)))
        .map(|line| Line::from(Span::styled(line, Style::default().fg(Color::White))))
        .collect()
}

fn colored_plain_lines(source: &str, width: usize, color: Color) -> Vec<Line<'static>> {
    let lines = source.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        return vec![Line::default()];
    }
    lines
        .into_iter()
        .map(|line| {
            Line::from(Span::styled(
                truncate_cells(line, width),
                Style::default().fg(color),
            ))
        })
        .collect()
}

struct SyntaxHighlightCache {
    language: String,
    prefix: String,
    rows: Vec<Vec<Span<'static>>>,
    state: (
        syntect::highlighting::HighlightState,
        syntect::parsing::ParseState,
    ),
}

thread_local! {
    static SYNTAX_HIGHLIGHT_CACHE: std::cell::RefCell<Option<SyntaxHighlightCache>> = const { std::cell::RefCell::new(None) };
}

fn highlighted_code_lines(language: &str, source: &str) -> Vec<Vec<Span<'static>>> {
    let (syntaxes, theme) = syntax_assets();
    SYNTAX_HIGHLIGHT_CACHE.with_borrow_mut(|slot| {
        if slot
            .as_ref()
            .is_some_and(|cache| cache.language != language || !source.starts_with(&cache.prefix))
        {
            *slot = None;
        }
        let cache = slot.get_or_insert_with(|| {
            let syntax = syntax_for_language(syntaxes, language)
                .unwrap_or_else(|| syntaxes.find_syntax_plain_text());
            SyntaxHighlightCache {
                language: language.to_string(),
                prefix: String::new(),
                rows: Vec::new(),
                state: HighlightLines::new(syntax, theme).state(),
            }
        });
        let mut highlighter =
            HighlightLines::from_state(theme, cache.state.0.clone(), cache.state.1.clone());
        let complete = source.rfind('\n').map_or(0, |index| index + 1);
        let spans = |highlighter: &mut HighlightLines<'_>, raw: &str| {
            let line = format!("{raw}\n");
            highlighter
                .highlight_line(&line, syntaxes)
                .unwrap_or_else(|_| vec![(syntect::highlighting::Style::default(), line.as_str())])
                .into_iter()
                .map(|(style, text)| (style, text.trim_end_matches('\n')))
                .filter(|(_, text)| !text.is_empty())
                .map(|(style, text)| {
                    Span::styled(
                        text.to_string(),
                        Style::default().fg(terminal_color(style.foreground)),
                    )
                })
                .collect::<Vec<_>>()
        };
        for raw in source[cache.prefix.len()..complete].lines() {
            cache.rows.push(spans(&mut highlighter, raw));
        }
        cache.prefix.push_str(&source[cache.prefix.len()..complete]);
        cache.state = highlighter.state();
        let mut rows = cache.rows.clone();
        // The unfinished line must be reparsed when the next chunk extends it.
        let mut highlighter =
            HighlightLines::from_state(theme, cache.state.0.clone(), cache.state.1.clone());
        for raw in source[complete..].lines() {
            rows.push(spans(&mut highlighter, raw));
        }
        if cache.prefix.len() > 1_048_576 {
            *slot = None;
        }
        rows
    })
}

fn syntax_lines(language: &str, source: &str, width: usize, wrap: bool) -> Vec<Line<'static>> {
    let digits = source.lines().count().max(1).to_string().len();
    let gutter_width = (digits + 3).min(CODE_GUTTER_WIDTH + digits);
    let content_width = width.saturating_sub(gutter_width).max(1);
    let mut output = Vec::new();

    for (index, highlighted) in highlighted_code_lines(language, source)
        .into_iter()
        .enumerate()
    {
        let mut spans = vec![Span::styled(
            format!("{:>digits$} │ ", index + 1),
            Style::default().fg(Color::DarkGray),
        )];
        spans.extend(highlighted);
        if wrap {
            for (row, mut line) in super::markdown::wrap_markdown_spans(&spans[1..], content_width)
                .into_iter()
                .enumerate()
            {
                line.spans.insert(
                    0,
                    if row == 0 {
                        spans[0].clone()
                    } else {
                        // A dashed gutter marks a row that continues the
                        // previous source line. Copying reads this back to
                        // rejoin the line, so the wrap never reaches the
                        // clipboard as a line break inside a command.
                        Span::styled(
                            format!("{:>digits$} \u{250a} ", ""),
                            Style::default().fg(Color::DarkGray),
                        )
                    },
                );
                output.push(line);
            }
        } else {
            output.push(clip_line(spans, content_width, gutter_width));
        }
    }
    if source.is_empty() {
        output.push(Line::from(Span::styled(
            "  · │ ",
            Style::default().fg(Color::DarkGray),
        )));
    }
    output
}

/// Building the syntax set re-compresses every context and takes long enough
/// to stall the first paint of a resumed thread that shows code or a diff.
/// Start it on a background thread so it overlaps startup I/O.
pub(crate) fn warm_syntax_assets() {
    let _ = std::thread::Builder::new()
        .name("syntax-warmup".into())
        .spawn(|| {
            syntax_assets();
        });
}

fn syntax_assets() -> (&'static SyntaxSet, &'static Theme) {
    static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
    static THEMES: OnceLock<ThemeSet> = OnceLock::new();
    let syntaxes = SYNTAXES.get_or_init(|| {
        let mut builder = SyntaxSet::load_defaults_newlines().into_builder();
        builder.add(
            SyntaxDefinition::load_from_str(TOML_SYNTAX, true, Some("TOML"))
                .expect("embedded TOML syntax definition must parse"),
        );
        builder.build()
    });
    let themes = THEMES.get_or_init(ThemeSet::load_defaults);
    (syntaxes, &themes.themes["base16-ocean.dark"])
}

fn syntax_for_language<'a>(syntaxes: &'a SyntaxSet, language: &str) -> Option<&'a SyntaxReference> {
    syntaxes
        .find_syntax_by_token(language)
        .or_else(|| syntaxes.find_syntax_by_extension(language))
        .or_else(|| match language {
            // Syntect's compact default catalog omits TypeScript. JavaScript
            // still highlights the shared syntax instead of dropping these
            // very common diffs to plain text.
            "ts" | "tsx" | "mts" | "cts" | "typescript" => syntaxes
                .find_syntax_by_extension("js")
                .or_else(|| syntaxes.find_syntax_by_token("javascript")),
            _ => None,
        })
}

fn diff_lines(source: &str, width: usize, source_language: Option<&str>) -> Vec<Line<'static>> {
    if width >= SPLIT_DIFF_MIN_WIDTH
        && diff_has_both_changes(source)
        && diff_fits_split_panes(source, width)
        && source.lines().any(|line| hunk_starts(line).is_some())
        && !source.lines().any(is_apply_patch_control_line)
    {
        split_diff_lines(source, width, source_language)
    } else {
        unified_diff_lines(source, width, source_language, false, false)
    }
}

/// Split panes clip, so a row wider than its pane uses the wrapping view.
fn diff_fits_split_panes(source: &str, width: usize) -> bool {
    let pane = width.saturating_sub(3) / 2;
    let content = pane.saturating_sub(diff_number_width(source).max(DIFF_NUMBER_WIDTH) + 5);
    source
        .lines()
        .filter(|line| !line.starts_with("+++") && !line.starts_with("---"))
        .filter_map(|line| line.strip_prefix(['+', '-', ' ']))
        .all(|text| UnicodeWidthStr::width(text) <= content)
}

fn diff_has_both_changes(source: &str) -> bool {
    let (mut additions, mut deletions) = (0usize, 0usize);
    for line in source.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    additions > 0 && deletions > 0
}

fn unified_diff_lines(
    source: &str,
    width: usize,
    source_language: Option<&str>,
    wrap: bool,
    compact: bool,
) -> Vec<Line<'static>> {
    let mut output = Vec::new();
    let (mut old_line, mut new_line) = (None, None);
    let number_width = diff_number_width(source);
    let number_width = if compact {
        number_width
    } else {
        number_width.max(DIFF_NUMBER_WIDTH)
    };
    let (syntaxes, theme) = syntax_assets();
    let mut highlighter = source_language
        .and_then(|language| syntax_for_language(syntaxes, language))
        .map(|syntax| HighlightLines::new(syntax, theme));
    let show_line_numbers = source.lines().any(|line| hunk_starts(line).is_some());
    let mut in_git_header = false;
    for raw in source.lines() {
        if let Some(path) = git_diff_header_path(raw) {
            // A later file starts: its numbering is its own, and its path
            // separates it from the previous file's hunks.
            in_git_header = true;
            (old_line, new_line) = (None, None);
            if !output.is_empty() {
                if wrap {
                    output.extend(plain_lines(path, width));
                } else {
                    output.push(Line::from(Span::styled(
                        pad_cells(path, width),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            continue;
        }
        if in_git_header && (is_git_extended_header(raw) || raw.starts_with("--- ")) {
            continue;
        }
        if let Some(path) = diff_file_path(raw) {
            if wrap {
                output.extend(plain_lines(path, width));
            }
            highlighter = path
                .rsplit_once('.')
                .and_then(|(_, extension)| syntax_for_language(syntaxes, extension))
                .map(|syntax| HighlightLines::new(syntax, theme));
            continue;
        }
        if is_apply_patch_control_line(raw) {
            continue;
        }
        if let Some((old, new)) = hunk_starts(raw) {
            in_git_header = false;
            old_line = Some(old);
            new_line = Some(new);
            continue;
        }
        if raw.starts_with("---") || raw.starts_with("+++") {
            if wrap {
                output.extend(plain_lines(raw, width));
            } else {
                output.push(Line::from(Span::styled(
                    pad_cells(raw, width),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            continue;
        }
        let (old_number, new_number, marker, text, background) =
            if let Some(text) = raw.strip_prefix('-') {
                let number = old_line;
                old_line = old_line.map(|line| line + 1);
                (number, None, '−', text, Some(DIFF_REMOVED_BG))
            } else if let Some(text) = raw.strip_prefix('+') {
                let number = new_line;
                new_line = new_line.map(|line| line + 1);
                (None, number, '+', text, Some(DIFF_ADDED_BG))
            } else {
                let numbers = (old_line, new_line);
                old_line = old_line.map(|line| line + 1);
                new_line = new_line.map(|line| line + 1);
                (
                    numbers.0,
                    numbers.1,
                    ' ',
                    raw.strip_prefix(' ').unwrap_or(raw),
                    None,
                )
            };
        output.extend(highlighted_diff_lines(
            old_number,
            new_number,
            marker,
            text,
            background,
            highlighter.as_mut(),
            syntaxes,
            width,
            show_line_numbers,
            number_width,
            compact,
        ));
    }
    output
}

/// A diff row wraps under a continuation gutter instead of clipping: long
/// prose rows such as Markdown tables are otherwise unreadable inline.
#[allow(clippy::too_many_arguments)]
fn highlighted_diff_lines(
    old_number: Option<usize>,
    new_number: Option<usize>,
    marker: char,
    text: &str,
    background: Option<Color>,
    highlighter: Option<&mut HighlightLines<'static>>,
    syntaxes: &SyntaxSet,
    width: usize,
    show_line_numbers: bool,
    number_width: usize,
    compact: bool,
) -> Vec<Line<'static>> {
    let prefix = if compact {
        // Use the destination line, except for deletions which only have a source line.
        format!("{}│ ", diff_number(new_number.or(old_number), number_width))
    } else if show_line_numbers {
        format!(
            "{} {} │ {marker} ",
            diff_number(old_number, number_width),
            diff_number(new_number, number_width)
        )
    } else {
        format!("{marker} ")
    };
    let marker_color = match (compact, marker) {
        (false, '+') => Color::LightGreen,
        (false, '−') => Color::LightRed,
        _ => Color::DarkGray,
    };
    let base_style = background
        .map(|color| Style::default().bg(color))
        .unwrap_or_default();
    let gutter_width = UnicodeWidthStr::width(prefix.as_str());
    let source = highlighted_source_spans(
        text,
        highlighter,
        syntaxes,
        base_style,
        Color::Gray,
        UnicodeWidthStr::width(text),
    );
    let mut gutter = Some(Span::styled(
        prefix,
        base_style.fg(marker_color).add_modifier(Modifier::BOLD),
    ));
    // Continuations use the code view's `┊` gutter, which copy rejoins.
    let continuation = Span::styled(
        if compact {
            format!("{}┊ ", " ".repeat(number_width))
        } else if show_line_numbers {
            // Keep the number-column separator in place on every visual row.
            format!(
                "{} {} │ ┊ ",
                " ".repeat(number_width),
                " ".repeat(number_width)
            )
        } else {
            "┊ ".into()
        },
        base_style.fg(Color::DarkGray),
    );
    super::markdown::wrap_markdown_spans(&source, width.saturating_sub(gutter_width).max(1))
        .into_iter()
        .map(|mut line| {
            let gutter = gutter.take().unwrap_or_else(|| continuation.clone());
            line.spans.insert(0, gutter);
            line.style = line.style.patch(base_style);
            line
        })
        .collect()
}

fn highlighted_source_spans(
    text: &str,
    highlighter: Option<&mut HighlightLines<'static>>,
    syntaxes: &SyntaxSet,
    base_style: Style,
    fallback_color: Color,
    width: usize,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut remaining = width;
    let line = format!("{text}\n");
    let highlighted =
        highlighter.and_then(|highlighter| highlighter.highlight_line(&line, syntaxes).ok());
    if let Some(highlighted) = highlighted {
        for (style, content) in highlighted {
            let content = content.trim_end_matches('\n');
            if content.is_empty() || remaining == 0 {
                continue;
            }
            let content = truncate_cells(content, remaining);
            remaining = remaining.saturating_sub(UnicodeWidthStr::width(content.as_str()));
            spans.push(Span::styled(
                content,
                base_style.fg(terminal_color(style.foreground)),
            ));
        }
    } else {
        let content = truncate_cells(text, remaining);
        remaining = remaining.saturating_sub(UnicodeWidthStr::width(content.as_str()));
        spans.push(Span::styled(content, base_style.fg(fallback_color)));
    }
    if remaining > 0 {
        spans.push(Span::styled(" ".repeat(remaining), base_style));
    }
    spans
}

fn diff_file_path(line: &str) -> Option<&str> {
    let path = [
        "*** Update File: ",
        "*** Add File: ",
        "*** Delete File: ",
        "+++ b/",
    ]
    .into_iter()
    .find_map(|prefix| line.strip_prefix(prefix))
    .or_else(|| line.strip_prefix("+++ "))?;
    (path != "/dev/null").then_some(path)
}

/// The new path named by a `diff --git a/X b/Y` file header.
fn git_diff_header_path(line: &str) -> Option<&str> {
    let paths = line.strip_prefix("diff --git ")?;
    Some(paths.rsplit_once(" b/").map_or(paths, |(_, path)| path))
}

/// Git's extended header lines between `diff --git` and the first hunk.
fn is_git_extended_header(line: &str) -> bool {
    [
        "index ",
        "old mode ",
        "new mode ",
        "deleted file mode ",
        "new file mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "Binary files ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn is_apply_patch_control_line(line: &str) -> bool {
    matches!(
        line,
        "*** Begin Patch" | "*** End Patch" | "@@" | "*** End of File"
    ) || line.starts_with("*** Update File: ")
        || line.starts_with("*** Add File: ")
        || line.starts_with("*** Delete File: ")
        || line.starts_with("*** Move to: ")
}

fn split_diff_lines(
    source: &str,
    width: usize,
    source_language: Option<&str>,
) -> Vec<Line<'static>> {
    let pane = width.saturating_sub(3) / 2;
    let number_width = diff_number_width(source).max(DIFF_NUMBER_WIDTH);
    let mut output = Vec::new();
    let mut pending_removed: VecDeque<(Option<usize>, &str)> = VecDeque::new();
    let (mut old_line, mut new_line) = (None, None);
    let mut syntax = SplitDiffSyntax::new(source_language);

    let mut in_git_header = false;
    for raw in source.lines() {
        if let Some(path) = git_diff_header_path(raw) {
            for (number, before) in pending_removed.drain(..) {
                output.push(split_diff_row(
                    number,
                    before,
                    None,
                    "",
                    pane,
                    number_width,
                    &mut syntax,
                ));
            }
            in_git_header = true;
            (old_line, new_line) = (None, None);
            if !output.is_empty() {
                output.push(Line::from(Span::styled(
                    pad_cells(path, width),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            continue;
        }
        if raw.starts_with("---")
            || raw.starts_with("+++")
            || diff_file_path(raw).is_some()
            || (in_git_header && is_git_extended_header(raw))
        {
            continue;
        }
        if let Some((old, new)) = hunk_starts(raw) {
            in_git_header = false;
            for (number, before) in pending_removed.drain(..) {
                output.push(split_diff_row(
                    number,
                    before,
                    None,
                    "",
                    pane,
                    number_width,
                    &mut syntax,
                ));
            }
            old_line = Some(old);
            new_line = Some(new);
            continue;
        }
        if raw.starts_with('-') {
            pending_removed.push_back((old_line, raw.strip_prefix('-').unwrap_or(raw)));
            old_line = old_line.map(|line| line + 1);
            continue;
        }
        if raw.starts_with('+') {
            let (before_number, before) = pending_removed.pop_front().unwrap_or((None, ""));
            output.push(split_diff_row(
                before_number,
                before,
                new_line,
                raw.strip_prefix('+').unwrap_or(raw),
                pane,
                number_width,
                &mut syntax,
            ));
            new_line = new_line.map(|line| line + 1);
            continue;
        }
        for (number, before) in pending_removed.drain(..) {
            output.push(split_diff_row(
                number,
                before,
                None,
                "",
                pane,
                number_width,
                &mut syntax,
            ));
        }
        let text = raw.strip_prefix(' ').unwrap_or(raw);
        output.push(split_context_row(
            old_line,
            new_line,
            text,
            pane,
            number_width,
            &mut syntax,
        ));
        old_line = old_line.map(|line| line + 1);
        new_line = new_line.map(|line| line + 1);
    }
    for (number, before) in pending_removed {
        output.push(split_diff_row(
            number,
            before,
            None,
            "",
            pane,
            number_width,
            &mut syntax,
        ));
    }
    output
}

struct SplitDiffSyntax {
    syntaxes: &'static SyntaxSet,
    before: Option<HighlightLines<'static>>,
    after: Option<HighlightLines<'static>>,
}

impl SplitDiffSyntax {
    fn new(source_language: Option<&str>) -> Self {
        let (syntaxes, theme) = syntax_assets();
        let syntax = source_language.and_then(|language| syntax_for_language(syntaxes, language));
        Self {
            syntaxes,
            before: syntax.map(|syntax| HighlightLines::new(syntax, theme)),
            after: syntax.map(|syntax| HighlightLines::new(syntax, theme)),
        }
    }
}

fn split_diff_row(
    before_number: Option<usize>,
    before: &str,
    after_number: Option<usize>,
    after: &str,
    pane: usize,
    number_width: usize,
    syntax: &mut SplitDiffSyntax,
) -> Line<'static> {
    let mut spans = split_diff_pane(
        before_number,
        '−',
        before,
        pane,
        number_width,
        DIFF_REMOVED_BG,
        syntax.before.as_mut(),
        syntax.syntaxes,
    );
    spans.push(Span::styled(
        " │ ",
        Style::default().fg(Color::DarkGray).bg(Color::Reset),
    ));
    spans.extend(split_diff_pane(
        after_number,
        '+',
        after,
        pane,
        number_width,
        DIFF_ADDED_BG,
        syntax.after.as_mut(),
        syntax.syntaxes,
    ));
    Line::from(spans).style(Style::default().bg(Color::Reset))
}

#[allow(clippy::too_many_arguments)]
fn split_diff_pane(
    number: Option<usize>,
    marker: char,
    text: &str,
    width: usize,
    number_width: usize,
    background: Color,
    highlighter: Option<&mut HighlightLines<'static>>,
    syntaxes: &SyntaxSet,
) -> Vec<Span<'static>> {
    let prefix = format!("{} │ {marker} ", diff_number(number, number_width));
    let content_width = width.saturating_sub(UnicodeWidthStr::width(prefix.as_str()));
    let Some(_) = number else {
        return vec![Span::styled(
            pad_cells(&format!("{} │   ", diff_number(None, number_width)), width),
            Style::default().fg(Color::DarkGray).bg(Color::Reset),
        )];
    };
    let base_style = Style::default().bg(background);
    let marker_color = if marker == '+' {
        Color::LightGreen
    } else {
        Color::LightRed
    };
    let mut spans = vec![Span::styled(
        prefix,
        base_style.fg(marker_color).add_modifier(Modifier::BOLD),
    )];
    spans.extend(highlighted_source_spans(
        text,
        highlighter,
        syntaxes,
        base_style,
        Color::White,
        content_width,
    ));
    spans
}

fn split_context_row(
    old_number: Option<usize>,
    new_number: Option<usize>,
    text: &str,
    pane: usize,
    number_width: usize,
    syntax: &mut SplitDiffSyntax,
) -> Line<'static> {
    let mut spans = split_context_pane(
        old_number,
        text,
        pane,
        number_width,
        syntax.before.as_mut(),
        syntax.syntaxes,
    );
    spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
    spans.extend(split_context_pane(
        new_number,
        text,
        pane,
        number_width,
        syntax.after.as_mut(),
        syntax.syntaxes,
    ));
    Line::from(spans)
}

fn split_context_pane(
    number: Option<usize>,
    text: &str,
    width: usize,
    number_width: usize,
    highlighter: Option<&mut HighlightLines<'static>>,
    syntaxes: &SyntaxSet,
) -> Vec<Span<'static>> {
    let prefix = format!("{} │   ", diff_number(number, number_width));
    let content_width = width.saturating_sub(UnicodeWidthStr::width(prefix.as_str()));
    let mut spans = vec![Span::styled(prefix, Style::default().fg(Color::DarkGray))];
    spans.extend(highlighted_source_spans(
        text,
        highlighter,
        syntaxes,
        Style::default(),
        Color::Gray,
        content_width,
    ));
    spans
}

fn diagnostic_lines(source: &str, width: usize) -> Vec<Line<'static>> {
    let mut output = Vec::new();
    let rendered = parsed_diagnostics(source)
        .unwrap_or_else(|| source.lines().map(str::to_string).collect::<Vec<String>>());
    for raw in &rendered {
        let lowercase = raw.to_ascii_lowercase();
        let (glyph, color) = if lowercase.contains("error") {
            ("×", Color::LightRed)
        } else if lowercase.contains("warning") || lowercase.contains("warn") {
            ("▲", Color::Yellow)
        } else if lowercase.contains("hint") {
            ("·", Color::LightCyan)
        } else {
            ("●", Color::Blue)
        };
        output.push(Line::from(vec![
            Span::styled(
                format!(" {glyph} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_cells(raw, width.saturating_sub(3)),
                Style::default().fg(color),
            ),
        ]));
    }
    output
}

fn parsed_diagnostics(source: &str) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(source).ok()?;
    let items = value
        .get("items")
        .and_then(serde_json::Value::as_array)
        .or_else(|| value.as_array())?;
    if items.is_empty() {
        return Some(vec!["✓ no diagnostics".to_string()]);
    }
    Some(
        items
            .iter()
            .map(|item| {
                let severity = match item.get("severity").and_then(serde_json::Value::as_u64) {
                    Some(1) => "error",
                    Some(2) => "warning",
                    Some(3) => "info",
                    Some(4) => "hint",
                    _ => "diagnostic",
                };
                let line = item
                    .pointer("/range/start/line")
                    .and_then(serde_json::Value::as_u64)
                    .map(|line| line + 1)
                    .unwrap_or(0);
                let character = item
                    .pointer("/range/start/character")
                    .and_then(serde_json::Value::as_u64)
                    .map(|character| character + 1)
                    .unwrap_or(0);
                let message = item
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("language-server diagnostic");
                format!(
                    "{severity} {line}:{character}  {}",
                    message.replace('\n', " ")
                )
            })
            .collect(),
    )
}

fn hunk_starts(line: &str) -> Option<(usize, usize)> {
    let mut fields = line.split_ascii_whitespace();
    (fields.next()? == "@@").then_some(())?;
    let old = fields
        .next()?
        .strip_prefix('-')?
        .split(',')
        .next()?
        .parse()
        .ok()?;
    let new = fields
        .next()?
        .strip_prefix('+')?
        .split(',')
        .next()?
        .parse()
        .ok()?;
    Some((old, new))
}

fn diff_number_width(source: &str) -> usize {
    let (mut old_line, mut new_line) = (None, None);
    let mut largest = 0;
    for raw in source.lines() {
        if let Some((old, new)) = hunk_starts(raw) {
            old_line = Some(old);
            new_line = Some(new);
            continue;
        }
        if raw.starts_with("---")
            || raw.starts_with("+++")
            || diff_file_path(raw).is_some()
            || is_apply_patch_control_line(raw)
        {
            continue;
        }
        if let Some(line) = old_line.filter(|_| !raw.starts_with('+')) {
            largest = largest.max(line);
            old_line = Some(line + 1);
        }
        if let Some(line) = new_line.filter(|_| !raw.starts_with('-')) {
            largest = largest.max(line);
            new_line = Some(line + 1);
        }
    }
    largest.to_string().len()
}

fn diff_number(number: Option<usize>, width: usize) -> String {
    number.map_or_else(|| " ".repeat(width), |number| format!("{number:>width$}"))
}

fn terminal_color(color: SyntectColor) -> Color {
    Color::Rgb(color.r, color.g, color.b)
}

fn clip_line(
    mut spans: Vec<Span<'static>>,
    content_width: usize,
    _gutter_width: usize,
) -> Line<'static> {
    let mut remaining = content_width;
    for span in spans.iter_mut().skip(1) {
        let width = UnicodeWidthStr::width(span.content.as_ref());
        if width > remaining {
            span.content = truncate_cells(span.content.as_ref(), remaining).into();
            remaining = 0;
        } else {
            remaining -= width;
        }
    }
    Line::from(spans)
}

fn truncate_cells(value: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(value) <= width {
        return value.to_string();
    }
    let keep = width.saturating_sub(1);
    let mut output = String::new();
    let mut cells = 0;
    for character in value.chars() {
        let character_width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        if cells + character_width > keep {
            break;
        }
        cells += character_width;
        output.push(character);
    }
    output.push('…');
    output
}

fn pad_cells(value: &str, width: usize) -> String {
    let mut value = truncate_cells(value, width);
    value.push_str(&" ".repeat(width.saturating_sub(UnicodeWidthStr::width(value.as_str()))));
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::time::Instant;

    #[test]
    fn diff_layout_tracks_the_available_terminal_width() {
        let diff = "@@ -1 +1 @@\n-old\n+new";
        let narrow = diff_lines(diff, 119, None);
        let wide = diff_lines(diff, 120, None);
        assert_eq!(narrow[0].to_string().matches('│').count(), 1);
        assert_eq!(wide[0].to_string().matches('│').count(), 3);
    }

    #[test]
    fn wrapped_diff_rows_keep_the_number_gutter_aligned() {
        let text = "const value = original_value + another_value + a_final_value;";
        for (marker, background) in [
            ("+", Some(DIFF_ADDED_BG)),
            ("-", Some(DIFF_REMOVED_BG)),
            (" ", None),
        ] {
            for width in [28, 40, 60] {
                let lines = unified_diff_lines(
                    &format!("@@ -12345 +67890 @@\n{marker}{text}"),
                    width,
                    Some("rs"),
                    true,
                    false,
                );
                assert!(lines.len() > 1, "fixture must wrap");
                let divider = lines[0].spans[0].content.find('│').unwrap();
                let gutter_width = lines[0].spans[0].width();
                for line in &lines {
                    assert_eq!(line.spans[0].content.find('│'), Some(divider));
                    assert_eq!(line.spans[0].width(), gutter_width);
                    assert_eq!(line.spans[0].style.bg, background);
                }
                for line in &lines[1..] {
                    assert!(line.spans[0].content.ends_with("│ ┊ "));
                    assert!(!line.spans[0].content.chars().any(|c| c.is_ascii_digit()));
                }
            }
        }
    }

    #[test]
    fn five_digit_diff_numbers_keep_one_aligned_gutter() {
        let diff = "@@ -5294 +5292 @@\n-old\n+new\n@@ -11701 +11694 @@\n context";
        let lines = diff_lines(diff, 120, None);
        let gutters = lines
            .iter()
            .map(|line| line.to_string().find('│').expect("number gutter"))
            .collect::<Vec<_>>();

        assert!(
            gutters.iter().all(|gutter| *gutter == gutters[0]),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.to_string().starts_with(" 5294"))
        );
    }

    #[test]
    fn largely_one_sided_diff_forces_unified_layout() {
        let additions = "@@ -1,1 +1,5 @@\n old\n+one\n+two\n+three\n+four";
        let deletions = "@@ -1,5 +1,1 @@\n old\n-one\n-two\n-three\n-four";
        assert_eq!(
            diff_lines(additions, 180, None)[0]
                .to_string()
                .matches('│')
                .count(),
            1
        );
        assert_eq!(
            diff_lines(deletions, 180, None)[0]
                .to_string()
                .matches('│')
                .count(),
            1
        );
    }

    #[test]
    fn mixed_but_unbalanced_diff_uses_split_layout() {
        let diff = "@@ -1 +1,3 @@\n-old\n+new one\n+new two\n+new three";
        assert_eq!(
            diff_lines(diff, 120, None)[0]
                .to_string()
                .matches('│')
                .count(),
            3
        );
    }

    #[test]
    fn removals_only_diff_uses_unified_layout() {
        let diff = "--- a/src/main.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-one\n-two";
        let lines = diff_lines(diff, 180, None);
        assert!(
            lines
                .iter()
                .all(|line| line.to_string().matches('│').count() <= 1),
            "a removals-only diff has no meaningful after pane: {lines:?}"
        );
        assert!(lines.iter().any(|line| line.to_string().contains("− one")));
    }

    #[test]
    fn later_git_file_headers_become_a_path_row_not_numbered_context() {
        let diff = "@@ -68,2 +70,2 @@\n const A: u8 = 1;\n-const B: u8 = 2;\n+const B: u8 = 3;\ndiff --git a/src/tests.rs b/src/tests.rs\nindex f06d636e..7762b49a 100644\n--- a/src/tests.rs\n+++ b/src/tests.rs\n@@ -2656,2 +2656,2 @@\n );\n-old();\n+new();";
        for width in [100, 200] {
            let rendered = diff_lines(diff, width, Some("rs"))
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            assert!(
                rendered.iter().all(|line| !line.contains("diff --git")
                    && !line.contains("index ")
                    && !line.contains("--- a/")),
                "{rendered:?}"
            );
            let heading = rendered
                .iter()
                .position(|line| line.trim() == "src/tests.rs")
                .expect("the second file is named");
            assert!(rendered[heading + 1].contains("2656"), "{rendered:?}");
        }
    }

    #[test]
    fn additions_only_patch_uses_unified_layout() {
        let diff = "*** Begin Patch\n*** Add File: src/main.rs\n+fn main() {\n+    println!(\"hi\");\n+}\n*** End Patch";
        let lines = diff_lines(diff, 180, Some("rs"));

        assert!(
            lines.iter().all(|line| !line.to_string().contains(" │ − ")),
            "an additions-only patch has no meaningful before pane: {lines:?}"
        );
        assert!(lines.iter().all(|line| !line.to_string().contains("***")));
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn streamed_code_matches_fresh_highlighting_across_partial_lines_and_replacements() {
        let source = "/* multi\nline */\r\nlet text = \"界\ncontinued\";\n// tail";
        let prefixes = source
            .char_indices()
            .map(|(end, _)| &source[..end])
            .chain(std::iter::once(source))
            .collect::<Vec<_>>();
        let expected = prefixes
            .iter()
            .map(|prefix| {
                SYNTAX_HIGHLIGHT_CACHE.with_borrow_mut(|cache| *cache = None);
                code_block_lines("rust", prefix, 12)
            })
            .collect::<Vec<_>>();
        SYNTAX_HIGHLIGHT_CACHE.with_borrow_mut(|cache| *cache = None);
        for (prefix, expected) in prefixes.iter().zip(expected) {
            assert_eq!(code_block_lines("rust", prefix, 12), expected, "{prefix:?}");
        }
        for (language, replacement) in [
            ("rust", "let replacement = 1;\n"),
            ("python", source),
            ("rust", ""),
        ] {
            let warm = code_block_lines(language, replacement, 30);
            SYNTAX_HIGHLIGHT_CACHE.with_borrow_mut(|cache| *cache = None);
            assert_eq!(warm, code_block_lines(language, replacement, 30));
        }
    }

    #[test]
    fn syntax_renderer_preserves_code_line_structure() {
        let lines = syntax_lines("rust", "fn main() {\n    println!(\"hi\");\n}", 80, false);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].to_string().contains("fn main"));
    }

    #[test]
    fn code_block_rows_rejoin_into_the_exact_source() {
        // A sudo command was clipped to fit the width, and the copy carried
        // the drawn ellipsis into the path, so the pasted command wrote to
        // `/etc/systemd/zram-generator.conf.d/20-memory-g\u{2026}` and failed.
        // Wrapping keeps every byte on screen, but only the gutter tells a
        // reader of these rows which ones resume a line, so this pins both:
        // nothing hidden, and the rows rejoin into the source exactly. A wrap
        // that turned into a newline inside the path would break the command
        // just as badly as the ellipsis did.
        let command =
            "sudo tee /etc/systemd/zram-generator.conf.d/20-memory-guard.conf > /dev/null";
        let source = format!("{command}\n[zram0]\nzram-size = min(ram / 2, 8192)");
        let rendered = code_block_lines("bash", &source, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        assert!(
            !rendered.iter().any(|row| row.contains('\u{2026}')),
            "a code row must not hide source behind an ellipsis: {rendered:#?}"
        );
        assert!(
            rendered.len() > source.lines().count(),
            "the long command has to wrap at width 40 for this to prove anything"
        );

        let mut lines: Vec<String> = Vec::new();
        for row in &rendered {
            let continuation = row.contains('\u{250a}');
            let separator = if continuation { '\u{250a}' } else { '\u{2502}' };
            let (_, content) = row
                .split_once(separator)
                .expect("every code row carries a gutter");
            let content = content.strip_prefix(' ').unwrap_or(content);
            match lines.last_mut() {
                Some(previous) if continuation => previous.push_str(content),
                _ => lines.push(content.to_string()),
            }
        }

        assert_eq!(lines.join("\n"), source);
        assert_eq!(lines[0], command);
    }

    #[test]
    fn command_renderer_omits_source_line_numbers() {
        let lines = code_block_lines("command", "just cli\ncargo check", 80);
        assert_eq!(lines[0].to_string(), "just cli");
        assert_eq!(lines[1].to_string(), "cargo check");
    }

    #[test]
    fn subagent_renderer_uses_the_shared_identity_colour() {
        let lines = code_block_lines("subagent", "TEAM · 1 subagent", 80);

        assert_eq!(
            lines[0].spans[0].style.fg,
            Some(super::super::SUBAGENT_PURPLE)
        );
    }

    /// The `**` markers are stripped per line now rather than by rewriting the
    /// source, so the stripping still has to happen for markers in the middle of
    /// a line, after a bullet, and on the last line of a stream that has not
    /// been terminated yet.
    #[test]
    fn reasoning_renderer_strips_bold_markers_outside_the_bold_block_path() {
        let lines = super::reasoning_lines(
            "- **first** thought\nsome **middle** text\ntrailing **unterminated",
            40,
        );
        let rendered: Vec<String> = lines.iter().map(Line::to_string).collect();
        assert_eq!(
            rendered,
            vec!["first thought", "some middle text", "trailing unterminated"]
        );
    }

    /// What one frame of a growing reasoning block actually costs.
    ///
    /// A measurement rather than a test: there is no bound worth gating CI on,
    /// because the number that matters is the one on the machine the user is
    /// on. It is `#[ignore]`d so it never gates CI, and run with
    ///
    /// ```text
    /// cargo test -p borg-tui --lib -- --ignored reasoning_frame_cost
    /// ```
    ///
    /// A frame is not a fresh render of a finished block: it is one more render
    /// of a block that has grown by a line since the last one. So the block is
    /// fed in a line at a time and the steady state timed, which is the number
    /// that decides how fast streamed text can appear - the loop raises its
    /// frame interval to at least the last draw's duration.
    #[test]
    #[ignore = "a measurement, not an assertion; run it on the machine you care about"]
    fn reasoning_frame_cost() {
        use std::time::{Duration, Instant};

        let width = 100;
        println!(
            "{:>7}  {:>9}  {:>14}  {:>16}",
            "lines", "bytes", "last frame", "whole stream"
        );
        for count in [50usize, 100, 200, 400, 800] {
            let lines: Vec<String> = (0..count)
                .map(|index| {
                    format!(
                        "considering whether the {index}th approach holds up, and what \
                         it would cost to be wrong about it"
                    )
                })
                .collect();
            let source = lines.join("\n");
            // The same lines with the last one still being written, which is the
            // state every frame except the last one sees.
            let mut partial = String::new();
            let mut last = Duration::ZERO;
            let stream = Instant::now();
            for line in &lines {
                let started = Instant::now();
                std::hint::black_box(super::tool_detail_lines(
                    "reasoning",
                    &partial,
                    width,
                    "> ",
                    false,
                ));
                last = started.elapsed();
                partial.push_str(line);
                partial.push('\n');
            }
            let whole = stream.elapsed();
            println!("{count:>7}  {:>9}  {last:>14?}  {whole:>16?}", source.len());
        }
    }

    /// The incremental render reuses the wrap of the lines that have been
    /// terminated, so the reuse has to be exactly right in the cases where it
    /// is allowed and refused where it is not. A cache that returned a stale
    /// line would mis-render reasoning without failing anything.
    #[test]
    fn the_reused_wrap_matches_a_full_render_in_every_case() {
        let render = |source: &str, width: usize| {
            super::reasoning_lines(source, width)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
        };

        // Grown the way a stream grows: the finished lines must come out the
        // same as if the whole thing had been rendered at once.
        let mut grown = String::new();
        let mut expected;
        for line in [
            "first line of reasoning",
            "second line that is quite a lot longer than the first one and will need wrapping at a narrow width",
            "third",
        ] {
            expected = render(&grown, 20);
            assert_eq!(render(&grown, 20), expected, "stable across a repeat");
            grown.push_str(line);
            grown.push('\n');
        }
        // A different width is a different render, so nothing may be reused.
        let narrow = render(&grown, 20);
        assert_ne!(narrow, render(&grown, 60), "width must change the output");

        // A stream that is replaced rather than extended - a new block, or a
        // different answer - must not inherit the previous one's lines.
        let replaced = "entirely different content that shares no prefix at all";
        let replaced_lines = render(replaced, 20);
        assert_eq!(replaced_lines, render(replaced, 20));
        assert!(
            !replaced_lines
                .iter()
                .any(|line| line.contains("first line"))
        );

        // The line still being written is always redone, so text arriving in
        // pieces on one line ends up whole and is not wrapped mid-word.
        let mut partial = String::from("a line that is still being written");
        let before = render(&partial, 80);
        partial.push_str(" and now it is finished");
        let after = render(&partial, 80);
        assert_eq!(
            after,
            vec!["a line that is still being written and now it is finished"],
            "the in-progress line must be re-rendered, got {before:?} then {after:?}"
        );
    }

    /// Not run: the renderer still folds adjacent bold segments into one line,
    /// so Codex summary headers that arrive back to back lose their split.
    /// Kept for whoever fixes the renderer. Enabling it fails today.
    #[allow(dead_code)]
    fn reasoning_renderer_separates_codex_bold_summary_segments() {
        let lines = tool_body_lines(
            "reasoning",
            "**Inspecting blank lines****Restoring card padding**",
            80,
            "  │ ",
        );

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].to_string(), "  │ Inspecting blank lines");
        assert_eq!(lines[1].to_string(), "  │ Restoring card padding");
        assert!(lines.iter().all(|line| !line.to_string().contains("**")));
        assert!(lines.iter().all(|line| !line.to_string().contains('•')));
    }

    /// Models separate thinking paragraphs with blank lines (`\n\n` or
    /// `\n\n\n`). Keeping one blank line between paragraphs — both on a full
    /// render and as blank lines stream in incrementally — prevents dense walls
    /// of italic text while avoiding leading, trailing, or doubled blank rows.
    #[test]
    fn reasoning_renderer_separates_paragraphs_with_a_blank_line_even_incrementally() {
        let render = |source: &str| {
            super::reasoning_lines(source, 80)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
        };

        let full = "\n\nFirst paragraph.\n\n\nSecond paragraph.\n\nThird paragraph.\n\n\n";
        let expected = vec![
            "First paragraph.",
            "",
            "Second paragraph.",
            "",
            "Third paragraph.",
        ];
        assert_eq!(render(full), expected);

        // Stream across newline boundaries to exercise `pending_blank` in the
        // incremental wrap cache.
        let mut streamed = String::new();
        for piece in [
            "First paragraph.",
            "\n",
            "\n",
            "\n",
            "Second",
            " paragraph.",
            "\n\n",
            "Third paragraph.\n\n\n",
        ] {
            streamed.push_str(piece);
            let _ = render(&streamed);
        }
        assert_eq!(render(&streamed), expected);
    }

    #[test]
    fn reasoning_renderer_preserves_explicit_lines_and_wraps_each_item() {
        let lines = tool_body_lines(
            "reasoning",
            "First sentence\nsecond sentence that continues the same thought.",
            42,
            "  │ ",
        );

        assert_eq!(lines[0].to_string(), "  │ First sentence");
        assert!(lines[1].to_string().starts_with("  │ second sentence"));
        assert!(lines[2..].iter().all(|line| {
            !line.to_string().contains("• ") && !line.to_string().trim().is_empty()
        }));
    }

    #[test]
    fn json_tool_bodies_show_data_not_escaped_source() {
        let source = r#"{"cwd":"/tmp","items":[{"id":1},"x"],"ok":true,"stdout":"one\ntwo"}"#;
        let rows = tool_body_lines("json", source, 60, "  │ ")
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                "  │ cwd: /tmp",
                "  │ items:",
                "  │   - id: 1",
                "  │   - x",
                "  │ ok: true",
                "  │ stdout:",
                "  │   one",
                "  │   two",
            ]
        );
    }

    #[test]
    fn expanded_tool_bodies_share_a_containment_gutter() {
        for (language, source) in [
            ("command", "cargo check"),
            ("json", "{\"path\":\"src/lib.rs\"}"),
            ("lsp", "warning 1:1  unused"),
            ("diff:rs", "@@ -1 +1 @@\n-old\n+new"),
        ] {
            let lines = tool_body_lines(language, source, 80, "  │ ");
            assert!(!lines.is_empty());
            assert!(
                lines
                    .iter()
                    .all(|line| line.to_string().starts_with("  │ "))
            );
        }
    }

    #[test]
    fn code_diff_combines_syntax_foregrounds_with_change_backgrounds() {
        let diff = "*** Update File: src/main.rs\n@@ -1 +1 @@\n-fn old() {}\n+fn main() {}";
        let lines = diff_lines(diff, 100, None);
        let added = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .expect("added Rust line");
        assert!(
            added
                .spans
                .iter()
                .any(|span| matches!(span.style.fg, Some(Color::Rgb(_, _, _)))),
            "syntax highlighting should retain an RGB foreground"
        );
        assert!(
            added
                .spans
                .iter()
                .any(|span| span.style.bg == Some(DIFF_ADDED_BG)),
            "added code should retain the diff background"
        );
    }

    #[test]
    fn path_annotated_diff_highlights_rust_without_file_headers() {
        let diff = "@@ -1 +1 @@\n-fn old() {}\n+fn main() {}";
        let lines = code_block_lines("diff:rs", diff, 100);
        let added = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .expect("added Rust line");
        assert!(
            added
                .spans
                .iter()
                .any(|span| matches!(span.style.fg, Some(Color::Rgb(_, _, _)))),
            "path-derived Rust syntax should be highlighted"
        );
    }

    #[test]
    fn multi_file_diff_switches_syntax_for_yaml_and_toml_hunks() {
        let diff = "*** Update File: config/app.yaml\n@@ -1 +1 @@\n-enabled: false\n+enabled: true\n*** Update File: Cargo.toml\n@@ -1 +1 @@\n-name = \"old\"\n+name = \"borg\"";
        let lines = code_block_lines("diff", diff, 100);

        for content in ["enabled: true", "name = \"borg\""] {
            let added = lines
                .iter()
                .find(|line| line.to_string().contains(content))
                .unwrap_or_else(|| panic!("missing highlighted line: {content}"));
            assert!(
                added
                    .spans
                    .iter()
                    .any(|span| matches!(span.style.fg, Some(Color::Rgb(_, _, _)))),
                "{content} should retain a syntax foreground: {added:?}"
            );
            assert!(
                added
                    .spans
                    .iter()
                    .any(|span| span.style.bg == Some(DIFF_ADDED_BG)),
                "{content} should retain the addition background: {added:?}"
            );
        }
    }

    #[test]
    fn default_syntax_catalog_covers_common_diff_filetypes() {
        let (syntaxes, _) = syntax_assets();
        for extension in [
            "yaml", "yml", "toml", "rs", "py", "js", "ts", "tsx", "go", "java", "c", "cpp", "cs",
            "rb", "php", "sh",
        ] {
            assert!(
                syntax_for_language(syntaxes, extension).is_some(),
                "missing syntax grammar for .{extension}"
            );
        }
    }

    #[test]
    fn wide_numbered_diff_uses_split_layout_with_a_language_hint() {
        let diff = "@@ -1 +1 @@\n-fn old() {}\n+fn main() {}";
        let lines = code_block_lines("diff:rs", diff, 180);

        assert!(
            lines
                .iter()
                .any(|line| line.to_string().matches('│').count() == 3),
            "wide numbered diff should use before/after panes: {lines:?}"
        );
        let changed = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .expect("split changed row");
        assert!(
            changed.spans.iter().any(|span| {
                span.style.bg == Some(DIFF_ADDED_BG)
                    && matches!(span.style.fg, Some(Color::Rgb(_, _, _)))
            }),
            "split diff should retain syntax and change colors: {changed:?}"
        );
    }

    #[test]
    fn split_diff_unpaired_rows_leave_missing_pane_neutral() {
        for (diff, missing_pane) in [("@@ -1,0 +1 @@\n+added", 0), ("@@ -1 +1,0 @@\n-removed", 1)] {
            let lines = split_diff_lines(diff, 180, None);
            let row = &lines[0];
            assert_eq!(row.style.bg, Some(Color::Reset));
            let blank = if missing_pane == 0 {
                &row.spans[0]
            } else {
                row.spans.last().unwrap()
            };
            assert_eq!(blank.style.bg, Some(Color::Reset));
            assert!(!blank.content.contains(['−', '+']));
        }
    }

    #[test]
    #[ignore = "explicit large split-diff rendering performance gate"]
    fn large_replacement_diff_profile() {
        const CHANGED_LINES: usize = 50_000;
        let mut diff = format!("@@ -1,{CHANGED_LINES} +1,{CHANGED_LINES} @@\n");
        for index in 0..CHANGED_LINES {
            writeln!(diff, "-before line {index}").expect("write removal");
        }
        for index in 0..CHANGED_LINES {
            writeln!(diff, "+after line {index}").expect("write addition");
        }

        let started = Instant::now();
        let lines = diff_lines(&diff, 180, None);
        let elapsed = started.elapsed();
        eprintln!("50k-line split replacement diff: {elapsed:?}");

        assert_eq!(lines.len(), CHANGED_LINES);
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "large split-diff rendering exceeded 100 ms: {elapsed:?}"
        );
    }
}
