//! Output cleanup, label stripping and refusal detection for translated titles.

use serde_json::Value;
use super::provider::append_content_text;

pub const RETRY_COOLDOWN_SECS: i64 = 300;
pub const MAX_TRANSLATION_CHARS: usize = 240;

pub fn strip_think_blocks(mut text: String) -> String {
    for tag in ["think", "thinking"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        loop {
            let lower = text.to_ascii_lowercase();
            if let Some(start) = lower.find(&open) {
                if let Some(rel_end) = lower[start + open.len()..].find(&close) {
                    let end = start + open.len() + rel_end + close.len();
                    text.replace_range(start..end, " ");
                } else {
                    text.truncate(start);
                    break;
                }
            } else {
                break;
            }
        }
    }
    // Reasoning models behind proxy gateways sometimes emit a literal  block.
    if let Some(end) = text.rfind("</think>") {
        text = text[end + "</think>".len()..].to_string();
    }
    text
}

pub fn trim_decoration_edges(input: &str) -> String {
    let mut s = input.trim().to_string();
    loop {
        let before = s.clone();
        s = s.trim().to_string();
        for mark in ["**", "__", "``", "`", "\"", "'", "“", "”", "‘", "’", "「", "」", "『", "』", "《", "》"] {
            if let Some(rest) = s.strip_prefix(mark) {
                s = rest.to_string();
            }
            if let Some(rest) = s.strip_suffix(mark) {
                s = rest.to_string();
            }
        }
        if let Some(rest) = s.strip_prefix('#') {
            s = rest.trim_start().to_string();
        }
        if let Some(rest) = s.strip_prefix("> ") {
            s = rest.to_string();
        }
        if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("• ")) {
            s = rest.to_string();
        }
        if s == before {
            break;
        }
    }
    s
}

pub fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_ascii() {
        let plen = prefix.len();
        if s.len() >= plen && s.as_bytes()[..plen].eq_ignore_ascii_case(prefix.as_bytes()) {
            return Some(&s[plen..]);
        }
        None
    } else {
        s.strip_prefix(prefix)
    }
}

pub const LABEL_PREFIXES: &[&str] = &[
    "简体中文译文：", "简体中文翻译：", "简体中文译文:", "简体中文翻译:", "简体中文：", "简体中文:",
    "中文翻译结果：", "中文翻译结果:", "中文译文：", "中文译文:", "中文翻译：", "中文翻译:", "中文：", "中文:",
    "翻译结果：", "翻译结果:", "翻译如下：", "翻译如下:", "翻译：", "翻译:", "译文：", "译文:", "译：", "译:",
    "中文标题：", "中文标题:", "中文版：", "中文版:", "译文如下：", "译文如下:",
    "simplified chinese translation:", "chinese translation:", "translated title:", "translation result:",
    "translation:", "translated:", "translation is:", "the translation is:", "output:", "result:", "answer:",
];

pub fn trim_label_separators(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | '-' | '—' | '–' | '=' | '>' | '→'))
        .trim()
}

pub fn line_value_after_label<'a>(line: &'a str, labels: &[&str]) -> Option<&'a str> {
    for label in labels {
        if let Some(rest) = strip_prefix_ci(line.trim(), label) {
            return Some(trim_label_separators(rest));
        }
    }
    None
}

pub fn clean_translation(raw: &str, original: &str) -> Result<String, String> {
    let mut text = strip_think_blocks(raw.replace("\r\n", "\n").replace('\r', "\n"));
    text = text.trim().to_string();
    if text.is_empty() {
        return Err("翻译服务返回了空译文".into());
    }
    // Code fences: keep their content; models often use ```text ... ``` for plain output.
    if text.starts_with("```") {
        if let Some(first_nl) = text.find('\n') {
            let inner = &text[first_nl + 1..];
            if let Some(end) = inner.rfind("```") {
                text = inner[..end].trim().to_string();
            }
        }
    }
    // Structured JSON output from prompts/providers that wrap results.
    let trimmed = text.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.starts_with('"') {
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            let mut picked = String::new();
            match &value {
                Value::String(s) => picked = s.clone(),
                Value::Array(_) => {
                    let mut refusal = None;
                    append_content_text(&value, &mut picked, &mut refusal);
                }
                Value::Object(obj) => {
                    for key in ["translation", "translated", "translated_text", "translation_zh", "zh", "text", "content", "result", "output"] {
                        if let Some(v) = obj.get(key) {
                            if let Some(s) = v.as_str() {
                                if !s.trim().is_empty() {
                                    picked = s.to_string();
                                    break;
                                }
                            } else if v.is_array() || v.is_object() {
                                let mut refusal = None;
                                let mut part = String::new();
                                append_content_text(v, &mut part, &mut refusal);
                                if !part.trim().is_empty() {
                                    picked = part;
                                    break;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            if !picked.trim().is_empty() {
                text = picked;
            }
        }
    }

    // Line-oriented cleanup handles labelled pairs (原文/译文, Original/Translation) and notes.
    let original_norm = original.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut kept: Vec<String> = Vec::new();
    let mut explicit_translation: Option<String> = None;
    let mut source_echo: Option<String> = None;
    let mut no_translation_needed = false;
    for raw_line in text.lines() {
        let line = trim_decoration_edges(raw_line);
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line_value_after_label(&line, &["原文：", "原文:", "原题：", "原题:", "原始标题：", "原始标题:", "original:", "original title:", "source:", "source text:"]) {
            // A source line is never the translated output.
            if !rest.is_empty() {
                source_echo = Some(rest.to_string());
            }
            continue;
        }
        if let Some(rest) = line_value_after_label(&line, LABEL_PREFIXES) {
            if !rest.is_empty() {
                explicit_translation = Some(rest.to_string());
            }
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if ["无需翻译", "不需要翻译", "不用翻译", "已经是中文", "已是中文", "无需再翻译", "no translation needed", "no need to translate", "already in chinese", "already chinese"]
            .iter()
            .any(|p| lower.contains(p))
        {
            no_translation_needed = true;
            continue;
        }
        let is_note = ["注：", "注:", "说明：", "说明:", "备注：", "备注:", "note:", "notes:", "explanation:", "reason:", "翻译说明：", "翻译说明:"]
            .iter()
            .any(|p| lower.starts_with(p));
        if is_note {
            continue;
        }
        let is_preamble = line.ends_with('：') || line.ends_with(':');
        if is_preamble
            && ["翻译", "译文", "结果", "如下", "以下", "translation", "result", "here is", "output"]
                .iter()
                .any(|p| lower.contains(p))
            && line.chars().count() <= 80
        {
            continue;
        }
        kept.push(line);
    }
    let joined = kept.join(" ").trim().to_string();
    if let Some(explicit) = explicit_translation {
        text = explicit;
    } else if !joined.is_empty() {
        text = joined;
    } else if let Some(source) = source_echo.as_deref().filter(|s| !s.trim().is_empty()) {
        // Models sometimes answer only "原文：<original>" for titles needing no change.
        text = source.to_string();
    } else if no_translation_needed {
        // "Already Chinese / no translation needed" -> keep the original title, not the note.
        text = original.trim().to_string();
    } else {
        // Only a preamble/note was present -> no usable translation text.
        return Err("模型只返回了标签或说明，未包含可用的译文".into());
    }

    // Some models emit "原文..." + "译文：..." on a single line; prefer the last translation marker.
    for marker in [
        "简体中文译文：", "简体中文翻译：", "中文译文：", "中文翻译：", "翻译结果：", "翻译如下：", "译文：", "译文:",
        "simplified chinese translation:", "chinese translation:", "translation:", "translated title:",
    ] {
        if let Some(rest) = strip_prefix_ci(&text, marker) {
            let rest = trim_label_separators(rest);
            if !rest.is_empty() {
                text = rest.to_string();
            }
        }
        // Search for the last marker when preceded by an "original" sentence. ASCII markers are
        // lowercased only for position discovery; non-ASCII byte lengths are preserved.
        let hay = text.to_ascii_lowercase();
        let needle = marker.to_ascii_lowercase();
        if let Some(pos) = hay.rfind(&needle) {
            if pos > 0 {
                let rest = trim_label_separators(&text[pos + needle.len()..]);
                if !rest.is_empty() {
                    text = rest.to_string();
                }
            }
        }
    }

    // Explanation-style outputs: "……可以翻译为：“译文”" / "translates to: ...".
    for marker in ["可以翻译为", "可翻译为", "翻译成", "翻译为", "译为", "translated as", "translates to"] {
        let hay = text.to_ascii_lowercase();
        let needle = marker.to_ascii_lowercase();
        if let Some(pos) = hay.rfind(&needle) {
            let rest = trim_label_separators(&text[pos + needle.len()..]);
            if !rest.is_empty() {
                text = rest.to_string();
            }
        }
    }

    text = trim_decoration_edges(&text);
    // Strip a leading echo of the original title when followed by the actual translation.
    let text_trim = text.trim();
    if let Some(rest) = text_trim.strip_prefix(original.trim()) {
        let rest = trim_label_separators(rest);
        let rest = trim_decoration_edges(rest);
        if !rest.is_empty() {
            text = rest;
        }
    }
    text = trim_decoration_edges(&text);
    text = text.split_whitespace().collect::<Vec<_>>().join(" ");

    if text.is_empty() {
        return Err("清理后译文为空".into());
    }
    if text.contains('\u{FFFD}') {
        return Err("译文包含乱码替换字符，已保留原文".into());
    }
    let lower = text.to_ascii_lowercase();
    let refusal_markers = [
        "i'm sorry", "i am sorry", "i can't help", "i cannot help", "i can't translate", "i cannot translate",
        "as an ai", "i'm unable to", "i am unable to", "cannot assist", "can't assist",
        "抱歉，我无法", "抱歉，我不能", "很抱歉，我无法", "作为人工智能", "作为一个ai", "作为一个 ai",
        "无法完成翻译", "不能提供翻译", "我不能协助", "我无法协助", "语言模型无法",
    ];
    if refusal_markers.iter().any(|p| lower.contains(p)) {
        return Err("模型返回了拒绝或解释性内容，已保留原文".into());
    }
    // A translation must be a title, not an essay. 240 CJK/other characters is already generous
    // for long live titles; reject instead of silently truncating corrupted output.
    if text.chars().count() > MAX_TRANSLATION_CHARS {
        return Err(format!("译文过长（{} 字符，上限 {}），已保留原文", text.chars().count(), MAX_TRANSLATION_CHARS));
    }
    if original_norm.eq_ignore_ascii_case(&text) {
        return Ok(original.trim().to_string());
    }
    Ok(text)
}
