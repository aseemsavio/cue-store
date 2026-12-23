use unicode_normalization::UnicodeNormalization;

/// Deterministic normalization: NFKC -> lowercase -> deunicode -> strip punctuation -> collapse whitespace.
pub fn norm(s: &str) -> String {
    let nfkc: String = s.nfkc().collect();
    let lower = nfkc.to_lowercase();
    let ascii = deunicode::deunicode(&lower);
    let mut out = String::with_capacity(ascii.len());
    let mut last_space = true;
    for ch in ascii.chars() {
        if ch.is_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_space = false;
        } else if (ch.is_whitespace() || ch.is_ascii_punctuation() || !ch.is_alphanumeric())
            && !last_space
        {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

/// Slug used for canonical entity names: normalized words joined with '-'.
pub fn slug(normalized: &str) -> String {
    let s: String = normalized.split_whitespace().collect::<Vec<_>>().join("-");
    if s.is_empty() {
        "unknown".to_string()
    } else {
        s
    }
}

/// Canonical predicate name: uppercase, non-alphanumeric -> '_', collapse and trim underscores.
pub fn canonical_predicate_key(raw: &str) -> String {
    let mut out = String::new();
    let mut last_us = false;
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() {
            out.extend(ch.to_uppercase());
            last_us = false;
        } else if !last_us {
            out.push('_');
            last_us = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "RELATED_TO".to_string()
    } else {
        trimmed
    }
}

#[derive(Debug, Clone)]
pub struct ParsedChunk {
    pub chunk_no: i32,
    pub section: Option<String>,
    pub text: String,
}

const WINDOW_CHARS: usize = 3200;
const OVERLAP_CHARS: usize = 320;

/// Split markdown content on headings, then into ~3200-char windows with 320-char overlap.
pub fn chunk_markdown(content: &str) -> Vec<ParsedChunk> {
    let mut sections: Vec<(Option<String>, String)> = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut cur_title: Option<String> = None;
    let mut cur_body = String::new();

    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&hashes) {
                let rest = &trimmed[hashes..];
                if rest.starts_with(' ') || rest.is_empty() || rest.starts_with('\t') {
                    let title = rest.trim().trim_end_matches('#').trim().to_string();
                    if !cur_body.trim().is_empty() || cur_title.is_some() {
                        sections.push((cur_title.clone(), std::mem::take(&mut cur_body)));
                    }
                    while let Some((lvl, _)) = stack.last() {
                        if *lvl >= hashes {
                            stack.pop();
                        } else {
                            break;
                        }
                    }
                    stack.push((hashes, title));
                    cur_title = Some(
                        stack
                            .iter()
                            .map(|(_, t)| t.as_str())
                            .filter(|t| !t.is_empty())
                            .collect::<Vec<_>>()
                            .join(" > "),
                    );
                    continue;
                }
            }
        }
        cur_body.push_str(line);
        cur_body.push('\n');
    }
    if !cur_body.trim().is_empty() || cur_title.is_some() {
        sections.push((cur_title, cur_body));
    }

    let mut out = Vec::new();
    let mut chunk_no: i32 = 0;
    for (section, body) in sections {
        let body_trim = body.trim();
        if body_trim.is_empty() {
            continue;
        }
        let chars: Vec<char> = body_trim.chars().collect();
        if chars.len() <= WINDOW_CHARS {
            out.push(ParsedChunk {
                chunk_no,
                section: section.clone(),
                text: body_trim.to_string(),
            });
            chunk_no += 1;
            continue;
        }
        let step = WINDOW_CHARS - OVERLAP_CHARS;
        let mut start = 0usize;
        while start < chars.len() {
            let end = (start + WINDOW_CHARS).min(chars.len());
            let text: String = chars[start..end].iter().collect();
            let text_trim = text.trim();
            if !text_trim.is_empty() {
                out.push(ParsedChunk {
                    chunk_no,
                    section: section.clone(),
                    text: text_trim.to_string(),
                });
                chunk_no += 1;
            }
            if end == chars.len() {
                break;
            }
            start += step;
        }
    }
    if out.is_empty() {
        out.push(ParsedChunk {
            chunk_no: 0,
            section: None,
            text: content.trim().to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_is_deterministic() {
        assert_eq!(norm("  Hello,   WORLD!! "), "hello world");
        assert_eq!(norm("Café-naïve"), "cafe naive");
        assert_eq!(norm("Aseem's   LIKES"), "aseem s likes");
        assert_eq!(norm(""), "");
    }

    #[test]
    fn slug_joins_words() {
        assert_eq!(slug("new york"), "new-york");
        assert_eq!(slug(""), "unknown");
    }

    #[test]
    fn predicate_keys() {
        assert_eq!(canonical_predicate_key("likes"), "LIKES");
        assert_eq!(canonical_predicate_key("  is a fan of  "), "IS_A_FAN_OF");
        assert_eq!(canonical_predicate_key("works-at"), "WORKS_AT");
        assert_eq!(canonical_predicate_key("---"), "RELATED_TO");
    }

    #[test]
    fn chunker_splits_headings_and_windows() {
        let md = "# Intro\nhello world\n## Details\nsome detail text\n# Next\nother";
        let chunks = chunk_markdown(md);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].section.as_deref(), Some("Intro"));
        assert_eq!(chunks[1].section.as_deref(), Some("Intro > Details"));
        assert_eq!(chunks[2].section.as_deref(), Some("Next"));
        assert_eq!(
            chunks.iter().map(|c| c.chunk_no).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        let big = "a".repeat(7000);
        let chunks = chunk_markdown(&big);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].text.chars().count(), 3200);
        assert_eq!(chunks[1].text.chars().count(), 3200);
        // overlap of 320 characters
        let c0: Vec<char> = chunks[0].text.chars().collect();
        let c1: Vec<char> = chunks[1].text.chars().collect();
        assert_eq!(&c0[2880..3200], &c1[0..320]);
    }
}
