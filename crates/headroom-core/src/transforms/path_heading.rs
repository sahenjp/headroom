//! Reversible directory headings for pure path listings (find, git diff
//! --name-only, rg -l). Upstream semantics: Headroom v0.46.0, Rust
//! transforms/pipeline/reformats/path_heading.rs and Python
//! transforms/lossless_compaction.py. No filesystem or model access.
//!
//! Default to '/' only: a backslash can be a literal in POSIX file names
//! or ordinary text. Only request both separators for known path listings.
//! Keep the selected separator mode for recovery. Unlike the upstream
//! unbounded Rust inverse, the public decoder takes a byte budget.

/// The conservative, slash-only transform and its explicit listing variant.
#[derive(Debug, Default, Clone, Copy)]
pub struct PathHeading;

/// A verified smaller representation. The mode matters for mixed separators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathFold {
    pub text: String,
    pub backslash: bool,
    original_bytes: usize,
}

impl PathFold {
    /// Reconstruct using the original length as a hard upper bound.
    pub fn unfold(&self) -> Option<String> {
        path_unheading(&self.text, self.original_bytes, self.backslash)
    }
}

impl PathHeading {
    /// Rust v0.46.0 mode: only publish if smaller in bytes and byte-exact.
    pub fn fold(&self, text: &str) -> Option<String> {
        verified(text, false)
    }

    /// Python listing=True mode: compare both candidates by character count.
    /// A tie stays slash-only. Never infer Windows syntax from prose.
    pub fn fold_listing(&self, text: &str) -> Option<PathFold> {
        let mut best = None;
        let mut limit = text.chars().count();
        for backslash in [false, true] {
            if backslash && !text.contains('\\') {
                break;
            }
            if let Some(folded) = verified(text, backslash) {
                let size = folded.chars().count();
                if size < limit {
                    limit = size;
                    best = Some(PathFold {
                        text: folded,
                        backslash,
                        original_bytes: text.len(),
                    });
                }
            }
        }
        best
    }
}

/// As with fold_grep_heading, preserve all bytes if compression cannot help.
pub fn fold_path_heading(text: &str) -> String {
    PathHeading.fold(text).unwrap_or_else(|| text.to_owned())
}

/// Raw slash-only encoding (possibly larger), for comparing upstream fixtures.
/// Use PathHeading::fold instead when compressing.
pub fn path_heading(text: &str) -> String {
    encode(text, false).unwrap_or_else(|| text.to_owned())
}

fn separator(c: char, backslash: bool) -> bool {
    c == '/' || (backslash && c == '\\')
}

// Split only data, never resolve paths. Exclude grep rows, markup and
// template closers. Each directory component needs a word character.
fn parse_row(line: &str, backslash: bool) -> Option<(&str, &str)> {
    let sep = |c| separator(c, backslash);
    let end = line.rfind(sep)?;
    let (prefix, base) = line.split_at(end + 1);
    if base.is_empty()
        || line.contains(|c: char| c.is_whitespace() || matches!(c, ':' | '<' | '>' | ';'))
    {
        return None;
    }
    let mut components = line[..end].split(sep);
    let valid_dir = |part: &str| part.contains(|c: char| c == '_' || c.is_alphanumeric());
    let first = components.next()?;
    match first {
        "" if line.starts_with('/') => {}
        "." | ".." => {}
        dir if valid_dir(dir) => return components.all(valid_dir).then_some((prefix, base)),
        _ => return None,
    }
    // Absolute /, ./ and ../ are roots, not directory names.
    valid_dir(components.next()?).then_some(())?;
    components.all(valid_dir).then_some((prefix, base))
}

fn encode(text: &str, backslash: bool) -> Option<String> {
    let mut out = String::new();
    let mut previous = "";
    let mut rows = 0usize;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        if line.is_empty() {
            out.push_str(raw);
            previous = "";
            continue;
        }
        let (prefix, base) = parse_row(line, backslash)?;
        rows += 1;
        if prefix != previous {
            out.push_str(prefix);
            out.push('\n');
            previous = prefix;
        }
        out.push_str(base);
        if raw.ends_with('\n') {
            out.push('\n');
        }
    }
    (rows >= 2).then_some(out)
}

// Feed borrowed pieces to a verifier or a bounded output buffer. Never
// allocate prefix.len() * row_count for an untrusted header.
fn decode(text: &str, backslash: bool, mut emit: impl FnMut(&str) -> Option<()>) -> Option<()> {
    let sep = |c| separator(c, backslash);
    let basename = |line: &str| !line.is_empty() && line != "\n" && !line.contains(sep);
    let mut prefix = "";
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(raw) = lines.next() {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        if line.ends_with(sep) && lines.peek().is_some_and(|next| basename(next)) {
            prefix = line;
            continue;
        }
        if !basename(raw) {
            prefix = "";
        }
        emit(prefix)?;
        emit(raw)?;
    }
    Some(())
}

fn verified(text: &str, backslash: bool) -> Option<String> {
    let folded = encode(text, backslash)?;
    if folded.len() >= text.len() {
        return None;
    }
    let mut remaining = text;
    decode(&folded, backslash, |part| {
        remaining = remaining.strip_prefix(part)?;
        Some(())
    })?;
    remaining.is_empty().then_some(folded)
}

/// Expand a known heading representation. Return None before emitting more
/// than max_bytes bytes, including newlines. This is not a format detector:
/// do not run it on arbitrary uncompressed output that looks like a heading.
pub fn path_unheading(text: &str, max_bytes: usize, backslash: bool) -> Option<String> {
    let mut out = String::with_capacity(text.len().min(max_bytes));
    decode(text, backslash, |part| {
        if part.len() > max_bytes - out.len() {
            return None;
        }
        out.push_str(part);
        Some(())
    })?;
    Some(out)
}
