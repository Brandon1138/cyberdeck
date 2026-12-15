//! V8 observes compareDisplayOrder in a specific direction. Missing and
//! explicit false each compare greater than the other, so even probing a
//! different midpoint can change the persisted order. Sort indices to avoid
//! copying launch records during merges.
use serde_json::Value;

pub(super) fn sort(rows: &mut [Value], less: impl Fn(&Value, &Value) -> bool) {
    let mut order: Vec<_> = (0..rows.len()).collect();
    timsort(&mut order, |a, b| less(&rows[a], &rows[b]));
    let mut values: Vec<_> = rows.iter_mut().map(Value::take).collect();
    for (row, i) in rows.iter_mut().zip(order) {
        *row = values[i].take();
    }
}

fn timsort(order: &mut [usize], less: impl Fn(usize, usize) -> bool) {
    let mut min_run = order.len();
    let mut remainder = 0;
    while min_run >= 64 {
        remainder |= min_run & 1;
        min_run >>= 1;
    }
    min_run += remainder;
    let mut start = 0;
    let mut stack = Vec::new();
    let mut min_gallop = 7;
    while start < order.len() {
        let run = &mut order[start..];
        let mut end = 1;
        if run.len() > 1 {
            let descending = less(run[1], run[0]);
            end += 1;
            while end < run.len() && less(run[end], run[end - 1]) == descending {
                end += 1;
            }
            if descending {
                run[..end].reverse();
            }
        }
        while end < run.len().min(min_run) {
            let (mut lo, mut hi) = (0, end);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if less(run[end], run[mid]) {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            run[lo..=end].rotate_right(1);
            end += 1;
        }
        stack.push((start, end));
        start += end;
        while let Some(mut i) = stack.len().checked_sub(2) {
            let violates = |i: usize| i > 0 && stack[i - 1].1 <= stack[i].1 + stack[i + 1].1;
            if start == order.len() || violates(i) || (i > 0 && violates(i - 1)) {
                if i > 0 && stack[i - 1].1 < stack[i + 1].1 {
                    i -= 1;
                }
            } else if stack[i].1 > stack[i + 1].1 {
                break;
            }
            let (base, left) = stack[i];
            let right = stack.remove(i + 1).1;
            stack[i].1 += right;
            merge(
                &mut order[base..base + left + right],
                left,
                &less,
                &mut min_gallop,
            );
        }
    }
}

// Exponential search from the selected end followed by binary refinement.
// The predicate describes the prefix, including equality only for GallopRight.
fn gallop(run: &[usize], reverse: bool, mirrored: bool, prefix: impl Fn(usize) -> bool) -> usize {
    let n = run.len();
    if n == 0 {
        return 0;
    }
    let (mut lo, mut hi) = (0, n);
    let mut offset = 0;
    while offset < n {
        let i = if reverse { n - 1 - offset } else { offset };
        let found = prefix(run[i]);
        if found {
            lo = i + 1;
        } else {
            hi = i;
        }
        if found == reverse {
            break;
        }
        offset = offset * 2 + 1;
    }
    while lo < hi {
        let mid = (lo + hi - usize::from(mirrored)) / 2;
        if prefix(run[mid]) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn merge(
    rows: &mut [usize],
    split: usize,
    less: &impl Fn(usize, usize) -> bool,
    threshold: &mut usize,
) {
    let start = gallop(&rows[..split], false, false, |x| !less(rows[split], x));
    if start == split {
        return;
    }
    let end = split + gallop(&rows[split..], true, false, |x| less(x, rows[split - 1]));
    if end == split {
        return;
    }
    let (a, b) = rows[start..end].split_at(split - start);
    let reverse = a.len() > b.len();
    // In both directions take B first and reserve the last A. For MergeHigh
    // reverse both runs and exchange their roles, comparing B against A throughout.
    let mut a = a.to_vec();
    let mut b = b.to_vec();
    if reverse {
        a.reverse();
        b.reverse();
        std::mem::swap(&mut a, &mut b);
    }
    let take_b = |x, y| if reverse { less(y, x) } else { less(x, y) };
    let mut out = Vec::with_capacity(end - start);
    out.push(b[0]);
    let (mut i, mut j) = (0, 1);
    let mut wins = [0, 0];
    while i + 1 < a.len() && j < b.len() {
        let second = take_b(b[j], a[i]);
        if second {
            out.push(b[j]);
            j += 1;
        } else {
            out.push(a[i]);
            i += 1;
        }
        wins[usize::from(!second)] = 0;
        wins[usize::from(second)] += 1;
        if i + 1 == a.len() || j == b.len() || wins[usize::from(second)] < *threshold {
            continue;
        }
        *threshold += 1;
        'galloping: while i + 1 < a.len() && j < b.len() {
            *threshold = (*threshold - 1).max(1);
            let mut longest = 0;
            // Both V8 merges gallop the original left run first. Mirroring
            // the arrays also mirrors binary-search midpoint rounding.
            for from_b in [reverse, !reverse] {
                if from_b {
                    let n = gallop(&b[j..], false, reverse, |x| take_b(x, a[i]));
                    out.extend_from_slice(&b[j..j + n]);
                    j += n;
                    longest = longest.max(n);
                    if j == b.len() {
                        break 'galloping;
                    }
                    out.push(a[i]);
                    i += 1;
                } else {
                    let n = gallop(&a[i..], false, reverse, |x| !take_b(b[j], x));
                    out.extend_from_slice(&a[i..i + n]);
                    i += n;
                    longest = longest.max(n);
                    if i + 1 >= a.len() {
                        break 'galloping;
                    }
                    out.push(b[j]);
                    j += 1;
                }
                if i + 1 >= a.len() || j == b.len() {
                    break 'galloping;
                }
            }
            if longest < 7 {
                *threshold += 1;
                break;
            }
        }
        wins = [0, 0];
    }
    out.extend_from_slice(&b[j..]);
    out.extend_from_slice(&a[i..]);
    if reverse {
        out.reverse();
    }
    rows[start..end].copy_from_slice(&out);
}
