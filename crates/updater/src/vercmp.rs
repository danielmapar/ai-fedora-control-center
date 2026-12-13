use std::cmp::Ordering;

pub fn parse_version_tuple(v: &str) -> Vec<u64> {
    let cleaned = v.trim().trim_start_matches(['v', 'V']);
    let mut out = Vec::new();
    let mut cur: Option<u64> = None;
    for b in cleaned.bytes() {
        if b.is_ascii_digit() {
            let d = (b - b'0') as u64;
            cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
        } else if let Some(n) = cur.take() {
            out.push(n);
        }
    }
    if let Some(n) = cur {
        out.push(n);
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

pub fn ver_cmp(a: &str, b: &str) -> Ordering {
    let mut ta = parse_version_tuple(a);
    let mut tb = parse_version_tuple(b);
    let n = ta.len().max(tb.len());
    ta.resize(n, 0);
    tb.resize(n, 0);
    ta.cmp(&tb)
}

/// Pure-Rust implementation of RPM's `rpmvercmp` (EVR: `[epoch:]version[-release]`,
/// supporting tilde `~` pre-releases, caret `^` post-releases, numeric > alpha segments,
/// and exact leading-zero stripping without spawning `rpmdev-vercmp`).
pub fn rpmvercmp_evr(a: &str, b: &str) -> Ordering {
    fn split_evr(s: &str) -> (u64, &str, &str) {
        let s = s.trim();
        let (epoch, rest) = if let Some((ep, r)) = s.split_once(':')
            && !ep.is_empty()
            && ep.bytes().all(|b| b.is_ascii_digit())
        {
            (ep.parse::<u64>().unwrap_or(0), r)
        } else {
            (0, s)
        };
        let (ver, rel) = rest.split_once('-').unwrap_or((rest, ""));
        (epoch, ver, rel)
    }

    fn cmp_part(a: &str, b: &str) -> Ordering {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        let mut ia = 0usize;
        let mut ib = 0usize;

        while ia < ab.len() || ib < bb.len() {
            while ia < ab.len()
                && !ab[ia].is_ascii_alphanumeric()
                && ab[ia] != b'~'
                && ab[ia] != b'^'
            {
                ia += 1;
            }
            while ib < bb.len()
                && !bb[ib].is_ascii_alphanumeric()
                && bb[ib] != b'~'
                && bb[ib] != b'^'
            {
                ib += 1;
            }

            // Tilde sorts older than everything (even end-of-string)
            let a_tilde = ia < ab.len() && ab[ia] == b'~';
            let b_tilde = ib < bb.len() && bb[ib] == b'~';
            if a_tilde || b_tilde {
                if !a_tilde {
                    return Ordering::Greater;
                }
                if !b_tilde {
                    return Ordering::Less;
                }
                ia += 1;
                ib += 1;
                continue;
            }

            // Caret sorts newer than end-of-string, older than other chars
            let a_caret = ia < ab.len() && ab[ia] == b'^';
            let b_caret = ib < bb.len() && bb[ib] == b'^';
            if a_caret || b_caret {
                if ia >= ab.len() {
                    return Ordering::Less;
                }
                if ib >= bb.len() {
                    return Ordering::Greater;
                }
                if !a_caret {
                    return Ordering::Greater;
                }
                if !b_caret {
                    return Ordering::Less;
                }
                ia += 1;
                ib += 1;
                continue;
            }

            if ia >= ab.len() || ib >= bb.len() {
                break;
            }

            let is_num = ab[ia].is_ascii_digit();
            let a_start = ia;
            let b_start = ib;
            if is_num {
                while ia < ab.len() && ab[ia].is_ascii_digit() {
                    ia += 1;
                }
                while ib < bb.len() && bb[ib].is_ascii_digit() {
                    ib += 1;
                }
            } else {
                while ia < ab.len() && ab[ia].is_ascii_alphabetic() {
                    ia += 1;
                }
                while ib < bb.len() && bb[ib].is_ascii_alphabetic() {
                    ib += 1;
                }
            }

            if ib == b_start {
                return if is_num {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }

            if is_num {
                let mut sa = &ab[a_start..ia];
                let mut sb = &bb[b_start..ib];
                while sa.len() > 1 && sa[0] == b'0' {
                    sa = &sa[1..];
                }
                while sb.len() > 1 && sb[0] == b'0' {
                    sb = &sb[1..];
                }
                match sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb)) {
                    Ordering::Equal => {}
                    ord => return ord,
                }
            } else {
                match ab[a_start..ia].cmp(&bb[b_start..ib]) {
                    Ordering::Equal => {}
                    ord => return ord,
                }
            }
        }

        if ia >= ab.len() && ib >= bb.len() {
            Ordering::Equal
        } else if ia < ab.len() {
            Ordering::Greater
        } else {
            Ordering::Less
        }
    }

    let (ea, va, ra) = split_evr(a);
    let (eb, vb, rb) = split_evr(b);
    ea.cmp(&eb)
        .then_with(|| cmp_part(va, vb))
        .then_with(|| cmp_part(ra, rb))
}
