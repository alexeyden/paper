use crate::{theme::Theme, wire::Color};
use std::{ops::Range, sync::LazyLock};
use syntect::{
    easy::HighlightLines,
    highlighting::{
        Color as SyntaxColor, StyleModifier, Theme as SyntaxTheme, ThemeItem, ThemeSettings,
    },
    parsing::SyntaxSet,
};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static LIGHT: LazyLock<SyntaxTheme> = LazyLock::new(|| palette(Theme::LIGHT, [98, 54, 124, 255]));
static DARK: LazyLock<SyntaxTheme> = LazyLock::new(|| palette(Theme::DARK, [207, 165, 232, 255]));

pub(crate) struct Span {
    pub(crate) bytes: Range<usize>,
    pub(crate) color: Color,
}

pub(crate) fn code(language: &str, text: &str, theme: Theme) -> Option<Vec<Span>> {
    let language = match language.to_ascii_lowercase().as_str() {
        "bash" | "sh" | "shell" => "sh",
        "text" | "txt" | "plain" | "plaintext" => return None,
        _ => language,
    };
    let syntax = SYNTAXES.find_syntax_by_token(language)?;
    let palette = if theme.code_paper == Theme::DARK.code_paper {
        &*DARK
    } else {
        &*LIGHT
    };
    let mut highlighter = HighlightLines::new(syntax, palette);
    let mut spans: Vec<Span> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        for (style, part) in highlighter.highlight_line(line, &SYNTAXES).ok()? {
            let end = offset + part.len();
            let SyntaxColor { r, g, b, a } = style.foreground;
            let color = [r, g, b, a];
            if color != theme.ink && end > offset {
                if let Some(last) = spans
                    .last_mut()
                    .filter(|last| last.bytes.end == offset && last.color == color)
                {
                    last.bytes.end = end;
                } else {
                    spans.push(Span {
                        bytes: offset..end,
                        color,
                    });
                }
            }
            offset = end;
        }
    }
    Some(spans)
}

fn palette(theme: Theme, keyword: Color) -> SyntaxTheme {
    let syntax_color = |[r, g, b, a]: Color| Some(SyntaxColor { r, g, b, a });
    SyntaxTheme {
        settings: ThemeSettings {
            foreground: syntax_color(theme.ink),
            background: syntax_color(theme.code_paper),
            ..ThemeSettings::default()
        },
        scopes: [
            ("comment", theme.muted),
            ("keyword, storage", keyword),
            ("string, entity.name", theme.accent),
            ("constant, support.type", theme.warn),
        ]
        .into_iter()
        .map(|(scope, color)| ThemeItem {
            scope: scope.parse().expect("valid built-in syntax scope"),
            style: StyleModifier {
                foreground: syntax_color(color),
                ..StyleModifier::default()
            },
        })
        .collect(),
        ..SyntaxTheme::default()
    }
}
