//! Markdown in a plain-text document: headers sized by the layouter, links found
//! in the text.

use std::{ops::Range, sync::Arc};

use eframe::egui::{
    self,
    text::{LayoutJob, TextFormat, TextWrapping},
    Color32, FontId,
};

pub(crate) fn markdown_layouter(
    ui: &egui::Ui,
    text: &str,
    wrap_width: f32,
    highlight: Option<&(Range<usize>, Color32)>,
) -> Arc<egui::Galley> {
    let font_id = FontId::monospace(14.0);
    let dark = ui.visuals().dark_mode;
    let regular = crate::theme::regular(dark);
    let header_blue = crate::theme::heading(dark);
    let link_color = crate::theme::link(dark);

    let mut job = LayoutJob::default();
    job.wrap = TextWrapping {
        max_width: wrap_width,
        ..Default::default()
    };

    let push = |job: &mut LayoutJob, s: &str, header: bool| {
        if s.is_empty() {
            return;
        }
        let base = if header { header_blue } else { regular };
        let mut last = 0;
        let add = |job: &mut LayoutJob, piece: &str, link: bool| {
            if piece.is_empty() {
                return;
            }
            job.append(
                piece,
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    line_height: Some(20.0),
                    color: if link { link_color } else { base },
                    underline: if link {
                        egui::Stroke::new(1.0_f32, link_color)
                    } else {
                        egui::Stroke::NONE
                    },
                    ..Default::default()
                },
            );
        };
        for (a, b) in find_links(s) {
            add(job, &s[last..a], false);
            add(job, &s[a..b], true);
            last = b;
        }
        add(job, &s[last..], false);
    };

    // Merge consecutive lines of the same style into one section so egui
    // hashes a handful of sections per frame instead of one per line.
    let (mut run_start, mut pos, mut run_header) = (0, 0, false);
    for line in text.split_inclusive('\n') {
        let header = is_markdown_header(line.trim_end_matches(['\n', '\r']));
        if header != run_header && pos > run_start {
            push(&mut job, &text[run_start..pos], run_header);
            run_start = pos;
        }
        run_header = header;
        pos += line.len();
    }
    push(&mut job, &text[run_start..], run_header);

    if let Some((range, color)) = highlight {
        for section in std::mem::take(&mut job.sections) {
            let start = section.byte_range.start.max(range.start);
            let end = section.byte_range.end.min(range.end);
            if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
                job.sections.push(section);
                continue;
            }
            if section.byte_range.start < start {
                let mut before = section.clone();
                before.byte_range.end = start;
                job.sections.push(before);
            }
            let mut marked = section.clone();
            marked.byte_range = start..end;
            marked.format.background = *color;
            job.sections.push(marked);
            if end < section.byte_range.end {
                let mut after = section;
                after.byte_range.start = end;
                job.sections.push(after);
            }
        }
    }
    ui.fonts(|f| f.layout_job(job))
}

/// Byte ranges of http(s) URLs in `text`.
pub(crate) fn find_links(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = text[from..].find("http") {
        let start = from + rel;
        let rest = &text[start..];
        if !(rest.starts_with("http://") || rest.starts_with("https://")) {
            from = start + 4;
            continue;
        }
        let mut parentheses = 0usize;
        let mut brackets = 0usize;
        let mut last_matched_delimiter_end = start;
        let mut end = text.len();
        for (offset, ch) in rest.char_indices() {
            if ch.is_whitespace() || matches!(ch, '<' | '>' | '"') {
                end = start + offset;
                break;
            }
            match ch {
                '(' => parentheses += 1,
                '[' => brackets += 1,
                ')' if parentheses > 0 => {
                    parentheses -= 1;
                    last_matched_delimiter_end = start + offset + 1;
                }
                ']' if brackets > 0 => {
                    brackets -= 1;
                    last_matched_delimiter_end = start + offset + 1;
                }
                _ => {}
            }
        }
        // Strip surrounding punctuation without removing a matched delimiter.
        while end > last_matched_delimiter_end
            && matches!(
                text.as_bytes()[end - 1],
                b'.' | b',' | b';' | b':' | b'!' | b'?' | b')' | b']' | b'\''
            )
        {
            end -= 1;
        }
        if end > start + 8 {
            out.push((start, end));
        }
        from = end.max(start + 4);
    }
    out
}

/// The URL under character index `idx`, if any.
pub(crate) fn link_at_char(text: &str, idx: usize) -> Option<String> {
    let byte = text.char_indices().nth(idx).map_or(text.len(), |(b, _)| b);
    find_links(text)
        .into_iter()
        .find(|&(a, b)| byte >= a && byte < b)
        .map(|(a, b)| text[a..b].to_string())
}

pub(crate) fn is_markdown_header(line: &str) -> bool {
    let line = line.trim_start_matches([' ', '\t']);
    let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
    (1..=6).contains(&hashes)
        && line
            .as_bytes()
            .get(hashes)
            .is_none_or(|byte| byte.is_ascii_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_keep_balanced_delimiters_and_internal_punctuation() {
        let text =
            "See (https://example.org/Écho_(one_(two))). http://[::1], https://example.org/?q=a,b!";
        let links: Vec<_> = find_links(text)
            .into_iter()
            .map(|(start, end)| &text[start..end])
            .collect();
        assert_eq!(
            links,
            [
                "https://example.org/Écho_(one_(two))",
                "http://[::1]",
                "https://example.org/?q=a,b",
            ]
        );
    }

    #[test]
    fn markdown_headers_are_detected() {
        assert!(is_markdown_header("# Title"));
        assert!(is_markdown_header("###   Spaced"));
        assert!(is_markdown_header("###### Six"));
        assert!(is_markdown_header("  ## Indented"));
        assert!(!is_markdown_header("#nospace"));
        assert!(!is_markdown_header("####### Seven"));
        assert!(!is_markdown_header("plain text"));
        assert!(!is_markdown_header(""));
    }
}
