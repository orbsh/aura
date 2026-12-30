//! Event names are sequences of segments (ADR-0065).
//!
//! `:` and `/` are ONE separator: `ui:add-to-cart` and `ui/add-to-cart` name the same event.
//! The segment vector is the identity; the text is a spelling. `*` is a wildcard only when it is
//! a whole segment (one segment), `**` is a whole segment matching any number of segments
//! (zero or more), and no other character is special — `.`, `-` and `_` are ordinary characters
//! inside a segment, left to the application's own naming.

use std::cmp::Ordering;

/// One parsed segment of a pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Segment {
    Literal(String),
    /// `*` — matches exactly one segment.
    Any,
    /// `**` — matches any number of segments, zero or more.
    Many,
}

/// Split an event name into its segments. `:` and `/` are both separators.
pub fn segments(name: &str) -> Result<Vec<String>, String> {
    if name.is_empty() {
        return Err("event name is empty".into());
    }
    let mut out = Vec::new();
    for part in name.split([':', '/']) {
        if part.is_empty() {
            return Err(format!("event name `{name}` has an empty segment"));
        }
        out.push(part.to_string());
    }
    Ok(out)
}

/// The canonical spelling of a name: its segments joined with `:`.
/// An unparseable string is handed back unchanged (validation is the caller's step).
pub fn canonical(name: &str) -> String {
    match segments(name) {
        Ok(segs) => segs.join(":"),
        Err(_) => name.to_string(),
    }
}

/// Parse a pattern: literal segments, `*` (one segment) and `**` (any depth).
/// A `*` that is not a whole segment is refused.
pub fn pattern_segments(name: &str) -> Result<Vec<Segment>, String> {
    let raw = segments(name)?;
    let mut out = Vec::with_capacity(raw.len());
    for part in raw {
        let seg = match part.as_str() {
            "*" => Segment::Any,
            "**" => Segment::Many,
            _ => {
                if part.contains('*') {
                    return Err(format!(
                        "event pattern `{name}`: `*` must occupy a whole segment"
                    ));
                }
                Segment::Literal(part)
            }
        };
        out.push(seg);
    }
    Ok(out)
}

/// Does this name carry any wildcard segment?
pub fn is_pattern(name: &str) -> bool {
    match pattern_segments(name) {
        Ok(segs) => segs.iter().any(|s| !matches!(s, Segment::Literal(_))),
        Err(_) => false,
    }
}

/// Validate an exact (non-pattern) event name — what `emits` and an exact `receives` key state.
pub fn validate_name(name: &str) -> Result<(), String> {
    let segs = segments(name)?;
    if segs.iter().any(|s| s.contains('*')) {
        return Err(format!(
            "event name `{name}`: `*` is only legal as a whole-segment wildcard in a pattern"
        ));
    }
    Ok(())
}

/// Validate a declaration pattern (an exact name is a pattern without wildcards).
pub fn validate_pattern(name: &str) -> Result<(), String> {
    pattern_segments(name).map(|_| ())
}

/// Does `pattern` match the concrete event `event`?
pub fn matches(pattern: &str, event: &str) -> bool {
    let Ok(pat) = pattern_segments(pattern) else {
        return false;
    };
    let Ok(ev) = segments(event) else {
        return false;
    };
    match_segments(&pat, &ev)
}

fn match_segments(pat: &[Segment], ev: &[String]) -> bool {
    match pat.first() {
        None => ev.is_empty(),
        Some(Segment::Literal(s)) => {
            ev.first().is_some_and(|e| e == s) && match_segments(&pat[1..], &ev[1..])
        }
        Some(Segment::Any) => ev.first().is_some() && match_segments(&pat[1..], &ev[1..]),
        Some(Segment::Many) => (0..=ev.len()).any(|k| match_segments(&pat[1..], &ev[k..])),
    }
}

fn rank(seg: &Segment) -> u8 {
    match seg {
        Segment::Literal(_) => 2,
        Segment::Any => 1,
        Segment::Many => 0,
    }
}

/// Order two patterns by specificity for one event: `Less` = more specific (asked first).
///
/// ADR-0065 §3: a pattern with no `**` precedes one with `**`; within a group, compare segment
/// by segment left to right, literal > `*` > `**`. Deterministic for any pair (unrelated
/// patterns fall back to their text), so a router can sort matches with it.
pub fn cmp_specificity(a: &str, b: &str) -> Ordering {
    let (Ok(pa), Ok(pb)) = (pattern_segments(a), pattern_segments(b)) else {
        return a.cmp(b);
    };
    let a_many = pa.iter().any(|s| matches!(s, Segment::Many));
    let b_many = pb.iter().any(|s| matches!(s, Segment::Many));
    if a_many != b_many {
        return a_many.cmp(&b_many);
    }
    for (x, y) in pa.iter().zip(pb.iter()) {
        let (rx, ry) = (rank(x), rank(y));
        if rx != ry {
            return ry.cmp(&rx);
        }
        if let (Segment::Literal(lx), Segment::Literal(ly)) = (x, y) {
            if lx != ly {
                return lx.cmp(ly);
            }
        }
    }
    pa.len().cmp(&pb.len()).then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separators_are_one_symbol_and_segments_drop_them() {
        assert_eq!(segments("ui:add-to-cart").unwrap(), ["ui", "add-to-cart"]);
        assert_eq!(segments("ui/add-to-cart").unwrap(), ["ui", "add-to-cart"]);
        assert_eq!(canonical("ui/add-to-cart"), "ui:add-to-cart");
        // `.`, `-`, `_` are ordinary characters inside a segment.
        assert_eq!(segments("order.created").unwrap(), ["order.created"]);
        assert_eq!(segments("ui:turn.submit").unwrap(), ["ui", "turn.submit"]);
    }

    #[test]
    fn empty_and_dangling_segments_are_refused() {
        assert!(segments("").is_err());
        assert!(segments("ui:").is_err());
        assert!(segments(":ui").is_err());
        assert!(segments("ui::x").is_err());
    }

    #[test]
    fn wildcard_must_occupy_a_whole_segment() {
        assert!(validate_pattern("ui:*").is_ok());
        assert!(validate_pattern("ui:*:id:*").is_ok());
        assert!(validate_pattern("ui:**").is_ok());
        assert!(validate_pattern("ui").is_ok());
        assert!(validate_pattern("ui:land*").is_err());
        assert!(validate_pattern("order.*").is_err());
        assert!(validate_pattern("*foo").is_err());
        assert!(validate_name("ui:*").is_err());
        assert!(validate_name("order.created").is_ok());
    }

    #[test]
    fn star_matches_one_segment_and_double_star_any_depth() {
        assert!(matches("ui:*", "ui:location"));
        assert!(matches("ui:*", "ui/add-to-cart"));
        assert!(!matches("ui:*", "ui:a:b"));
        assert!(!matches("ui:*", "ui"));
        assert!(matches("ui:*:id:*", "ui:x:id:1"));
        assert!(!matches("ui:*:id:*", "ui:id:1"));
        assert!(matches("ui:**", "ui"));
        assert!(matches("ui:**", "ui:location"));
        assert!(matches("ui:**", "ui:a:b:c"));
        assert!(matches("**:x", "a:b:x"));
        assert!(matches("**:x", "x"));
        assert!(matches("ui:**:id", "ui:id"));
        assert!(matches("ui:**:id", "ui:a:b:id"));
        assert!(!matches("ui:**:id", "uix:a:id"));
    }

    #[test]
    fn specificity_is_no_double_star_first_then_left_to_right() {
        let mut v = vec!["ui:**", "ui:*:id:*", "ui:x:id:*", "ui:*:id:1"];
        v.sort_by(|a, b| cmp_specificity(a, b));
        assert_eq!(
            v,
            vec!["ui:x:id:*", "ui:*:id:1", "ui:*:id:*", "ui:**"],
            "literal beats * left to right; no ** beats **"
        );
    }

    #[test]
    fn a_no_double_star_pattern_precedes_one_with_it() {
        assert_eq!(
            cmp_specificity("ui:*:x", "ui:a:**"),
            Ordering::Less,
            "the no-** group comes first even when the ** pattern has an earlier literal"
        );
    }
}

/// Can ONE concrete event name match BOTH patterns? (An exact name is a pattern with no
/// wildcards.) Used by the static `read` / `required` checks of ADR-0065 §4: a dispatch point
/// and a subscription overlap when some name they admit is shared.
pub fn overlap(a: &str, b: &str) -> bool {
    let (Ok(pa), Ok(pb)) = (pattern_segments(a), pattern_segments(b)) else {
        return false;
    };
    let mut memo = std::collections::HashMap::new();
    overlap_at(&pa, &pb, 0, 0, &mut memo)
}

fn overlap_at(
    a: &[Segment],
    b: &[Segment],
    i: usize,
    j: usize,
    memo: &mut std::collections::HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(&v) = memo.get(&(i, j)) {
        return v;
    }
    let res = if i == a.len() || j == b.len() {
        a[i..].iter().all(|s| matches!(s, Segment::Many))
            && b[j..].iter().all(|s| matches!(s, Segment::Many))
    } else {
        match (&a[i], &b[j]) {
            (Segment::Many, _) => {
                overlap_at(a, b, i + 1, j, memo) || overlap_at(a, b, i, j + 1, memo)
            }
            (_, Segment::Many) => {
                overlap_at(a, b, i, j + 1, memo) || overlap_at(a, b, i + 1, j, memo)
            }
            (Segment::Literal(x), Segment::Literal(y)) => {
                x == y && overlap_at(a, b, i + 1, j + 1, memo)
            }
            _ => overlap_at(a, b, i + 1, j + 1, memo),
        }
    };
    memo.insert((i, j), res);
    res
}
