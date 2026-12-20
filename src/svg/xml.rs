//! Minimal XML element tree (tags, attributes, nesting only).

use std::collections::HashMap;

const MAX_ELEMENTS: usize = 65_536;
/// Tree nesting cap: bounds traversal recursion *and* the recursive
/// `Drop` of the element tree on hostile input.
const MAX_NESTING: usize = 256;

#[derive(Clone)]
pub(super) struct Element {
    pub(super) tag: String,
    pub(super) attrs: HashMap<String, String>,
    pub(super) children: Vec<Element>,
}

fn normalize_tag(raw: String) -> String {
    match raw.split_once(':') {
        Some(("svg", local)) => local.to_string(),
        _ => raw,
    }
}

fn starts_with(chars: &[char], index: usize, pattern: &str) -> bool {
    pattern
        .chars()
        .enumerate()
        .all(|(offset, expected)| chars.get(index + offset) == Some(&expected))
}

fn find_sequence(chars: &[char], mut index: usize, pattern: &str) -> Option<usize> {
    while index < chars.len() {
        if starts_with(chars, index, pattern) {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn attach(element: Element, stack: &mut [Element], roots: &mut Vec<Element>) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(element);
    } else {
        roots.push(element);
    }
}

pub(super) fn parse_elements(text: &str) -> Vec<Element> {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut roots: Vec<Element> = Vec::new();
    let mut stack: Vec<Element> = Vec::new();
    let mut count = 0usize;
    let mut i = 0usize;

    while i < len {
        if chars[i] != '<' {
            i += 1;
            continue;
        }
        if starts_with(&chars, i, "<!--") {
            i = find_sequence(&chars, i + 4, "-->")
                .map(|pos| pos + 3)
                .unwrap_or(len);
            continue;
        }
        if starts_with(&chars, i, "<![CDATA[") {
            i = find_sequence(&chars, i + 9, "]]>")
                .map(|pos| pos + 3)
                .unwrap_or(len);
            continue;
        }
        if starts_with(&chars, i, "<?") {
            i = find_sequence(&chars, i + 2, "?>")
                .map(|pos| pos + 2)
                .unwrap_or(len);
            continue;
        }
        if starts_with(&chars, i, "<!") {
            // Declaration (DOCTYPE etc.), possibly with an internal subset.
            let mut bracket_depth = 0i32;
            let mut j = i + 2;
            while j < len {
                match chars[j] {
                    '[' => bracket_depth += 1,
                    ']' => bracket_depth = (bracket_depth - 1).max(0),
                    '>' if bracket_depth == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            i = j.saturating_add(1);
            continue;
        }
        if i + 1 < len && chars[i + 1] == '/' {
            let name_start = i + 2;
            let mut k = name_start;
            while k < len && !chars[k].is_whitespace() && chars[k] != '>' {
                k += 1;
            }
            let raw: String = chars[name_start..k]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();
            let name = normalize_tag(raw);
            let mut j = k;
            while j < len && chars[j] != '>' {
                j += 1;
            }
            i = j.saturating_add(1);
            if let Some(pos) = stack.iter().rposition(|element| element.tag == name) {
                while stack.len() > pos {
                    let element = stack.pop().expect("stack len > pos");
                    attach(element, &mut stack, &mut roots);
                }
            }
            continue;
        }

        // Opening tag: scan to '>' respecting quoted attribute values.
        let tag_start = i + 1;
        let mut j = tag_start;
        let mut quote: Option<char> = None;
        while j < len {
            match quote {
                Some(q) => {
                    if chars[j] == q {
                        quote = None;
                    }
                }
                None => {
                    if chars[j] == '"' || chars[j] == '\'' {
                        quote = Some(chars[j]);
                    } else if chars[j] == '>' {
                        break;
                    }
                }
            }
            j += 1;
        }
        if j >= len {
            break;
        }
        let inner: String = chars[tag_start..j].iter().collect();
        i = j + 1;
        let inner_trimmed = inner.trim_end();
        let self_closing = inner_trimmed.ends_with('/');
        let body = if self_closing {
            inner_trimmed[..inner_trimmed.len() - 1].trim_end()
        } else {
            inner_trimmed
        };
        let body_chars: Vec<char> = body.chars().collect();
        let mut name_end = 0usize;
        while name_end < body_chars.len()
            && !body_chars[name_end].is_whitespace()
            && body_chars[name_end] != '/'
        {
            name_end += 1;
        }
        let raw: String = body_chars[..name_end]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        let tag = normalize_tag(raw);
        if tag.is_empty() {
            continue;
        }
        let rest: String = body_chars[name_end..].iter().collect();
        let element = Element {
            tag,
            attrs: parse_attrs(&rest),
            children: Vec::new(),
        };
        count += 1;
        if count > MAX_ELEMENTS {
            break;
        }
        if self_closing || stack.len() >= MAX_NESTING {
            // Past the nesting cap the element is kept but flattened
            // into its parent, so the tree can never get deep enough to
            // overflow the stack while dropping it.
            attach(element, &mut stack, &mut roots);
        } else {
            stack.push(element);
        }
    }
    while let Some(element) = stack.pop() {
        attach(element, &mut stack, &mut roots);
    }
    roots
}

/// Attribute map for one tag: lowercased names to trimmed values.
fn parse_attrs(tag_inner: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let chars: Vec<char> = tag_inner.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '/' || chars[i] == '>') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let name_start = i;
        while i < chars.len()
            && !chars[i].is_whitespace()
            && chars[i] != '='
            && chars[i] != '>'
            && chars[i] != '/'
        {
            i += 1;
        }
        if name_start == i {
            i += 1;
            continue;
        }
        let name: String = chars[name_start..i]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            continue;
        }
        i += 1;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let value = if chars[i] == '"' || chars[i] == '\'' {
            let quote = chars[i];
            i += 1;
            let value_start = i;
            while i < chars.len() && chars[i] != quote {
                i += 1;
            }
            let value: String = chars[value_start..i].iter().collect();
            if i < chars.len() {
                i += 1;
            }
            value
        } else {
            let value_start = i;
            while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '>' {
                i += 1;
            }
            chars[value_start..i].iter().collect::<String>()
        };
        attrs.insert(name, value.trim().to_string());
    }
    attrs
}

pub(super) fn parse_style(style: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for declaration in style.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value
            .trim()
            .trim_end_matches("!important")
            .trim()
            .to_string();
        if !name.is_empty() && !value.is_empty() {
            map.insert(name, value);
        }
    }
    map
}

pub(super) fn prop<'a>(
    attrs: &'a HashMap<String, String>,
    style: &'a HashMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    style
        .get(name)
        .or_else(|| attrs.get(name))
        .map(String::as_str)
}

pub(super) fn number_list(s: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        if chars[i] == '-' || chars[i] == '+' {
            i += 1;
        }
        let mut saw_digit = false;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
            saw_digit = true;
        }
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
                saw_digit = true;
            }
        }
        if !saw_digit {
            i = start + 1;
            continue;
        }
        if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
            let save = i;
            i += 1;
            if i < chars.len() && (chars[i] == '-' || chars[i] == '+') {
                i += 1;
            }
            let exp_start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i == exp_start {
                i = save;
            }
        }
        if let Ok(value) = chars[start..i].iter().collect::<String>().parse::<f32>() {
            out.push(value);
        }
    }
    out
}

pub(super) fn number_attr(attrs: &HashMap<String, String>, name: &str) -> Option<f32> {
    attrs
        .get(name)
        .and_then(|value| number_list(value).first().copied())
}
