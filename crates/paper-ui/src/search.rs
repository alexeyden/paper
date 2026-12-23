use crate::wire::Rect;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

#[derive(Debug)]
pub(crate) struct TextMap {
    pub(crate) text: String,
    spans: Vec<Span>,
    collect_bounds: bool,
}

#[derive(Debug)]
struct Span {
    bytes: Range<usize>,
    bounds: Rect,
    scale: f32,
}

impl TextMap {
    pub(crate) fn new(collect_bounds: bool) -> Self {
        Self {
            text: String::new(),
            spans: Vec::new(),
            collect_bounds,
        }
    }

    pub(crate) fn separate(&mut self, separator: char) {
        if !self.text.is_empty() && !self.text.ends_with(separator) {
            self.text.push(separator);
        }
    }

    pub(crate) fn push(
        &mut self,
        text: &str,
        shown: &str,
        [x, y]: [f32; 2],
        scale: f32,
        right: bool,
    ) {
        if text.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(text);
        if !self.collect_bounds {
            return;
        }
        let width = shown.width() as f32 * scale;
        self.spans.push(Span {
            bytes: start..self.text.len(),
            bounds: [if right { x - width } else { x }, y, width, scale],
            scale,
        });
    }

    pub(crate) fn equation(&mut self, tex: &str, bounds: Rect) {
        let start = self.text.len();
        self.text.push_str(tex);
        if self.collect_bounds {
            self.spans.push(Span {
                bytes: start..self.text.len(),
                bounds,
                scale: 0.,
            });
        }
    }

    pub(crate) fn bounds(&self, bytes: Range<usize>) -> Vec<Rect> {
        let start = self
            .spans
            .partition_point(|span| span.bytes.end <= bytes.start);
        self.spans[start..]
            .iter()
            .take_while(|span| span.bytes.start < bytes.end)
            .map(|span| {
                // A rendered equation is a single searchable object.
                if span.scale == 0. {
                    return span.bounds;
                }
                let [x, y, width, height] = span.bounds;
                let start = span.bytes.start.max(bytes.start);
                let end = span.bytes.end.min(bytes.end);
                let left = self.text[span.bytes.start..start].width() as f32 * span.scale;
                let right = self.text[span.bytes.start..end].width() as f32 * span.scale;
                // A match in elided text highlights the ellipsis.
                let left = if left >= width {
                    (width - span.scale).max(0.0)
                } else {
                    left
                };
                [x + left, y, (right.min(width) - left).max(0.0), height]
            })
            .collect()
    }
}

/// A case-insensitive substring index with matches reported in the original UTF-8 text.
pub struct Text {
    folded: String,
    offsets: Vec<(Range<usize>, Range<usize>)>,
}

impl Text {
    pub fn new(source: String) -> Self {
        if source.is_ascii() {
            return Self {
                folded: source.to_ascii_lowercase(),
                offsets: Vec::new(),
            };
        }
        let mut folded = String::new();
        let mut offsets = Vec::new();
        for (offset, ch) in source.char_indices() {
            let start = folded.len();
            folded.extend(ch.to_lowercase());
            if folded.len() - start != ch.len_utf8() {
                offsets.push((start..folded.len(), offset..offset + ch.len_utf8()));
            }
        }
        Self { folded, offsets }
    }

    pub fn matches<'a>(&'a self, query: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
        self.folded.match_indices(query).map(|(start, value)| {
            self.original(start, false)..self.original(start + value.len(), true)
        })
    }

    fn original(&self, offset: usize, end: bool) -> usize {
        let index = self
            .offsets
            .partition_point(|(folded, _)| folded.start < offset);
        let Some((folded, original)) = index.checked_sub(1).map(|index| &self.offsets[index])
        else {
            return offset;
        };
        if offset >= folded.end {
            original.end + (offset - folded.end)
        } else if end {
            original.end
        } else {
            original.start
        }
    }
}
