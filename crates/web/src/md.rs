use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};

pub const OPEN_PREFIX: &str = "#open:";

fn resolve(href: &str, base: &str) -> Option<String> {
    let dir = base.rsplit_once('/').map_or("", |(d, _)| d);
    let joined = if let Some(abs) = href.strip_prefix('/') {
        abs.to_owned()
    } else if dir.is_empty() {
        href.to_owned()
    } else {
        format!("{dir}/{href}")
    };
    let joined = joined.split('#').next().unwrap_or("");
    let mut out: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            s => out.push(s),
        }
    }
    (!out.is_empty()).then(|| out.join("/"))
}

fn has_scheme(h: &str) -> bool {
    h.starts_with("//")
        || h.split_once(':').is_some_and(|(s, _)| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        })
}

fn link(dest: &str, base: &str) -> String {
    let h = dest.trim();
    if h.starts_with("http://")
        || h.starts_with("https://")
        || h.starts_with("mailto:")
        || h.starts_with('#')
    {
        h.to_owned()
    } else if has_scheme(h) {
        "#".to_owned()
    } else if h.starts_with('/') && crate::media_kind::kind_of(h).is_some() {
        format!("{OPEN_PREFIX}{}", encode_component(h))
    } else {
        resolve(h, base).map_or_else(|| "#".to_owned(), |p| format!("{OPEN_PREFIX}{p}"))
    }
}

/// A media file named in a code span or embedded with image syntax becomes a link that opens
/// the file viewer. Absolute paths stay absolute; the hub reads media outside the workspace too.
fn media_link(path: &str, base: &str, text: &str, code: bool) -> Option<String> {
    let target = if path.starts_with('/') {
        path.to_owned()
    } else {
        resolve(path, base)?
    };
    let shown = if code {
        format!("<code>{}</code>", escape(text))
    } else {
        format!("▶ {}", escape(text))
    };
    Some(format!(
        "<a class=\"md-media\" href=\"{OPEN_PREFIX}{}\">{shown}</a>",
        encode_component(&target)
    ))
}

pub(crate) fn encode_component(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// 返回 (img 的 src, 「Copy path」复制的内容)。src 为空表示不支持，直接显示占位。
fn image(dest: &str, base: &str, ws: &str) -> (String, String) {
    let h = dest.trim();
    if h.starts_with("https://") || h.starts_with("http://") {
        return (h.to_owned(), h.to_owned());
    }
    if h.starts_with("data:image/") && !h.starts_with("data:image/svg") {
        return (h.to_owned(), String::new());
    }
    let local = h.strip_prefix("file://").unwrap_or(h);
    if local.starts_with('/') {
        let p = js_free_decode(local);
        return (raw_url(ws, &p), p);
    }
    if has_scheme(h) {
        return (String::new(), h.to_owned());
    }
    resolve(h, base).map_or_else(|| (String::new(), h.to_owned()), |p| (raw_url(ws, &p), p))
}

fn raw_url(ws: &str, path: &str) -> String {
    if ws.is_empty() {
        return String::new();
    }
    format!("/api/workspaces/{ws}/raw?path={}", encode_component(path))
}

/// file:// 链接里的 %20 之类；解不开就原样用。
fn js_free_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|x| u8::from_str_radix(x, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn attr(s: &str) -> String {
    escape(s).replace('"', "&quot;")
}

/// 对话里的一张图：居中、懒加载，悬停出现复制按钮；点击、失败占位和复制由 js/images.js 处理。
#[must_use]
pub fn figure(src: &str, path: &str, name: &str, alt: &str, ws: &str, big: bool) -> String {
    let name = if name.is_empty() {
        path.split(['?', '#'])
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty() && !n.starts_with("data:"))
            .unwrap_or("image")
    } else {
        name
    };
    let state = if big {
        " data-state=\"big\""
    } else if src.is_empty() {
        " data-state=\"failed\""
    } else {
        ""
    };
    let img = if src.is_empty() {
        String::new()
    } else {
        format!(
            "<img src=\"{}\" alt=\"{}\" loading=\"lazy\" decoding=\"async\">",
            attr(src),
            attr(if alt.is_empty() { name } else { alt })
        )
    };
    let path_btn = if path.is_empty() {
        ""
    } else {
        "<button type=\"button\" data-img=\"path\">Copy path</button>"
    };
    format!(
        "<span class=\"cc-img\"{state} data-path=\"{}\" data-name=\"{}\" data-ws=\"{}\">{img}\
<span class=\"cc-imgbar\"><button type=\"button\" data-img=\"copy\">Copy image</button>{path_btn}</span>\
<span class=\"cc-imgalt\"></span></span>",
        attr(path),
        attr(name),
        attr(ws)
    )
}

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

/// Keep the same block order as the renderer. Only closed, unindented POSIX
/// fences whose displayed text is the literal source can become drafts.
pub fn shell_blocks(src: &str) -> Vec<Option<&str>> {
    use pulldown_cmark::CodeBlockKind;
    Parser::new_ext(src, options())
        .into_offset_iter()
        .filter_map(|(event, range)| {
            let Event::Start(Tag::CodeBlock(kind)) = event else {
                return None;
            };
            Some(match kind {
                CodeBlockKind::Fenced(lang)
                    if matches!(lang.as_ref(), "sh" | "shell")
                        && (range.start == 0 || src.as_bytes()[range.start - 1] == b'\n') =>
                {
                    shell_fence(&src[range], &lang)
                }
                _ => None,
            })
        })
        .collect()
}

fn shell_fence<'a>(src: &'a str, lang: &str) -> Option<&'a str> {
    let (opening, rest) = src.split_once('\n')?;
    let fence = opening.strip_suffix(lang)?;
    let marker = fence.as_bytes().first()?;
    if fence.len() < 3 || !matches!(marker, b'`' | b'~') || !fence.bytes().all(|b| b == *marker) {
        return None;
    }
    let last = rest.strip_suffix('\n').unwrap_or(rest);
    let end = last.rfind('\n')? + 1;
    let closing = last[end..].trim_end_matches([' ', '\t']);
    let script = &rest[..end];
    (closing.len() >= fence.len() && closing.bytes().all(|b| b == *marker)
        && !script.trim().is_empty() && script.len() <= 4096
        && !script.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')
            || matches!(c, '\u{00ad}'|'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')))
        .then_some(script)
}

pub fn render(src: &str, base: &str, ws: &str) -> String {
    let mut pic: Option<(String, String, String)> = None;
    let mut clip: Option<(String, String)> = None;
    let events = Parser::new_ext(src, options()).filter_map(|ev| {
        if let Some((_, alt)) = clip.as_mut() {
            return match ev {
                Event::End(TagEnd::Image) => {
                    let (dest, alt) = clip.take().unwrap_or_default();
                    let name = dest.rsplit('/').next().unwrap_or(&dest).to_owned();
                    let text = if alt.trim().is_empty() { name } else { alt };
                    Some(Event::InlineHtml(CowStr::from(
                        media_link(&dest, base, &text, false).unwrap_or_else(|| escape(&text)),
                    )))
                }
                Event::Text(t) | Event::Code(t) => {
                    alt.push_str(&t);
                    None
                }
                _ => None,
            };
        }
        if let Some((_, _, alt)) = pic.as_mut() {
            return match ev {
                Event::End(TagEnd::Image) => {
                    let (s, p, alt) = pic.take().unwrap_or_default();
                    Some(Event::InlineHtml(CowStr::from(figure(
                        &s, &p, "", &alt, ws, false,
                    ))))
                }
                Event::Text(t) | Event::Code(t) => {
                    alt.push_str(&t);
                    None
                }
                _ => None,
            };
        }
        Some(match ev {
            Event::Html(h) | Event::InlineHtml(h) => Event::Text(h),

            Event::Code(c) | Event::Text(c) if insight(&c).is_some() => {
                Event::InlineHtml(CowStr::from(insight(&c).unwrap_or_default()))
            }
            Event::Code(c)
                if crate::media_kind::mentioned(&c)
                    .and_then(|p| media_link(p, base, &c, true))
                    .is_some() =>
            {
                let p = crate::media_kind::mentioned(&c).unwrap_or_default();
                Event::InlineHtml(CowStr::from(
                    media_link(p, base, &c, true).unwrap_or_default(),
                ))
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Link {
                link_type,
                dest_url: CowStr::from(link(&dest_url, base)),
                title,
                id,
            }),
            Event::Start(Tag::Image { dest_url, .. })
                if crate::media_kind::kind_of(dest_url.trim())
                    .is_some_and(|k| k != crate::media_kind::Media::Image) =>
            {
                clip = Some((dest_url.trim().to_owned(), String::new()));
                return None;
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                let (s, p) = image(&dest_url, base, ws);
                pic = Some((s, p, String::new()));
                return None;
            }
            e => e,
        })
    });
    let mut out = String::with_capacity(src.len() * 3 / 2);
    pulldown_cmark::html::push_html(&mut out, events);
    out.replace("<table>", "<div class=\"md-table\"><table>")
        .replace("</table>", "</table></div>")
}

fn insight(c: &str) -> Option<String> {
    let t = c.trim();
    if t.starts_with('★') && (t.contains('─') || t.chars().count() < 40) {
        let label = t.trim_end_matches(['─', ' ']);
        return Some(format!(
            "<span class=\"md-insight\">{}</span>",
            escape(label)
        ));
    }
    (t.chars().count() >= 3 && t.chars().all(|ch| ch == '─'))
        .then(|| "<span class=\"md-rule\"></span>".to_owned())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_drafts_preserve_only_complete_explicit_posix_fences_in_block_order() {
        let text = "    indented\n\n```bash\necho bash\n```\n\n~~~shell\nprintf '\t%s' 'a  b'\n\t: x\n~~~~\n\n```sh extra\necho option\n```\n\n```sh\nincomplete\n";
        assert_eq!(
            shell_blocks(text),
            [
                None,
                None,
                Some("printf '\t%s' 'a  b'\n\t: x\n"),
                None,
                None
            ]
        );
        assert_eq!(
            shell_blocks("```sh\nprintf '<a>&'\n```"),
            [Some("printf '<a>&'\n")]
        );
        for text in [
            "```SH\nhi\n```",
            "```sh\n \n```",
            "```sh\necho a\r\n```",
            "> ```sh\n> inside\n> ```",
            "```sh\necho \u{202e}abc\n```",
        ] {
            assert_eq!(shell_blocks(text), [None], "{text:?}");
        }
        assert_eq!(
            shell_blocks(&format!("```sh\n{}\n```", "x".repeat(4096))),
            [None]
        );
    }

    #[test]
    fn resolves_relative_links_inside_workspace() {
        assert_eq!(resolve("b.md", "docs/a.md").as_deref(), Some("docs/b.md"));
        assert_eq!(resolve("../x.rs", "docs/a.md").as_deref(), Some("x.rs"));
        assert_eq!(resolve("../../x.rs", "docs/a.md"), None);
        assert_eq!(link("javascript:alert(1)", "a.md"), "#");
        assert_eq!(link("b.md", "docs/a.md"), "#open:docs/b.md");
    }

    #[test]
    fn raw_html_is_shown_as_text() {
        let html = render(
            "<script>x</script>\n\n![p](<img/a b.png>)",
            "README.md",
            "w1",
        );
        assert!(!html.contains("<script>"));
        assert!(html.contains("/api/workspaces/w1/raw?path=img%2Fa%20b.png"));
    }

    #[test]
    fn images_become_figures() {
        let html = render("![shot](</tmp/a b.png>) ![](https://x.io/c.jpg)", "", "w1");
        assert!(html.contains(r#"class="cc-img""#));
        assert!(html.contains("raw?path=%2Ftmp%2Fa%20b.png"), "{html}");
        assert!(html.contains(r#"data-path="/tmp/a b.png""#), "{html}");
        assert!(html.contains(r#"data-name="c.jpg""#));
        assert!(html.contains(r#"alt="shot""#));
        let bad = render("![x](javascript:alert(1))", "", "w1");
        assert!(bad.contains(r#"data-state="failed""#) && !bad.contains("<img"));
    }

    #[test]
    fn media_paths_open_in_the_viewer() {
        let html = render("Saved `videos/out.mp4` and `notes.txt`.", "", "w1");
        assert!(
            html.contains(r##"<a class="md-media" href="#open:videos%2Fout.mp4"><code>videos/out.mp4</code></a>"##),
            "{html}"
        );
        assert!(html.contains("<code>notes.txt</code>"));
        let abs = render("See `/tmp/run 1.mp4` and `/tmp/run.mp4`", "", "w1");
        assert!(abs.contains(r##"href="#open:%2Ftmp%2Frun.mp4""##), "{abs}");
        assert!(!abs.contains("run%201"), "{abs}");
        let embedded = render("![demo](clips/a.webm)", "docs/x.md", "w1");
        assert!(
            embedded
                .contains(r##"<a class="md-media" href="#open:docs%2Fclips%2Fa.webm">▶ demo</a>"##),
            "{embedded}"
        );
        assert!(!embedded.contains("<img"));
        assert_eq!(link("/srv/out/a.mov", "a.md"), "#open:%2Fsrv%2Fout%2Fa.mov");
        assert_eq!(link("/srv/out/a.rs", "a.md"), "#open:srv/out/a.rs");
    }

    #[test]
    fn insight_markers_become_label_and_rule() {
        let html = render("`★ Insight ─────`\n- a\n\n`─────────`", "", "w1");
        assert!(html.contains(r#"<span class="md-insight">★ Insight</span>"#));
        assert!(html.contains(r#"<span class="md-rule"></span>"#));
        assert!(!html.contains("<code>"));
        let plain = render("★ Insight ─────\n\n- a\n\n─────────", "", "w1");
        assert!(plain.contains("md-insight") && plain.contains("md-rule"));
    }
}
