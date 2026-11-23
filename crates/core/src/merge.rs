//! Two-way, line-based merge of two versions of a text file.

use similar::{DiffTag, TextDiff};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Same(String),
    Differ { current: String, copy: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Current,
    Copy,
    Both,
}

/// Splits two texts into matching stretches and differences, in order.
pub fn parts(current: &str, copy: &str) -> Vec<Part> {
    let diff = TextDiff::from_lines(current, copy);
    let old: Vec<String> = diff.iter_old_slices().map(|s| s.to_string()).collect();
    let new: Vec<String> = diff.iter_new_slices().map(|s| s.to_string()).collect();
    let mut out: Vec<Part> = Vec::new();
    for op in diff.ops() {
        let old_text = old[op.old_range()].concat();
        let new_text = new[op.new_range()].concat();
        if op.tag() == DiffTag::Equal {
            out.push(Part::Same(old_text));
        } else if let Some(Part::Differ { current, copy }) = out.last_mut() {
            current.push_str(&old_text);
            copy.push_str(&new_text);
        } else {
            out.push(Part::Differ { current: old_text, copy: new_text });
        }
    }
    out
}

/// Counts non-blank lines found only in the first and only in the second text.
/// Order and trailing spaces don't count, so a moved line isn't reported as lost.
pub fn unique_lines(first: &str, second: &str) -> (usize, usize) {
    let mut counts: HashMap<&str, isize> = HashMap::new();
    for line in first.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        *counts.entry(line).or_default() += 1;
    }
    for line in second.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        *counts.entry(line).or_default() -= 1;
    }
    let only_first = counts.values().filter(|n| **n > 0).sum::<isize>();
    let only_second = -counts.values().filter(|n| **n < 0).sum::<isize>();
    (only_first as usize, only_second as usize)
}

pub fn differences(parts: &[Part]) -> usize {
    parts.iter().filter(|p| matches!(p, Part::Differ { .. })).count()
}

/// Builds the merged text, or None until every difference has a pick.
pub fn build(parts: &[Part], picks: &[Option<Pick>]) -> Option<String> {
    if picks.len() != differences(parts) {
        return None;
    }
    let mut picks = picks.iter();
    let mut out = String::new();
    for part in parts {
        match part {
            Part::Same(text) => out.push_str(text),
            Part::Differ { current, copy } => match (*picks.next()?)? {
                Pick::Current => out.push_str(current),
                Pick::Copy => out.push_str(copy),
                Pick::Both => {
                    out.push_str(current);
                    if !current.is_empty() && !current.ends_with('\n') && !copy.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(copy);
                }
            },
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "one\ntwo\nthree\nfour\n";
    const B: &str = "one\nTWO\nthree\nfour\nfive\n";

    #[test]
    fn finds_each_difference() {
        let p = parts(A, B);
        assert_eq!(differences(&p), 2);
        assert_eq!(p[1], Part::Differ { current: "two\n".into(), copy: "TWO\n".into() });
    }

    #[test]
    fn builds_from_picks() {
        let p = parts(A, B);
        assert_eq!(build(&p, &[Some(Pick::Current), Some(Pick::Current)]).unwrap(), A);
        assert_eq!(build(&p, &[Some(Pick::Copy), Some(Pick::Copy)]).unwrap(), B);
        assert_eq!(
            build(&p, &[Some(Pick::Both), Some(Pick::Copy)]).unwrap(),
            "one\ntwo\nTWO\nthree\nfour\nfive\n"
        );
    }

    #[test]
    fn counts_lines_only_in_each_version() {
        assert_eq!(unique_lines("a\nb\n", "b\na\nc\n\n"), (0, 1));
        assert_eq!(unique_lines("a\na\nb  \n", "a\nb\nc\n"), (1, 1));
    }

    #[test]
    fn needs_every_pick() {
        let p = parts(A, B);
        assert!(build(&p, &[Some(Pick::Copy), None]).is_none());
        assert!(build(&p, &[Some(Pick::Copy)]).is_none());
    }

    #[test]
    fn both_keeps_lines_apart_without_a_final_newline() {
        let p = parts("a", "b");
        assert_eq!(build(&p, &[Some(Pick::Both)]).unwrap(), "a\nb");
    }
}
