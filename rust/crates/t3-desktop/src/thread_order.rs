//! Order keys of the Pinned and Active sections (`shared/pinOrderKey.ts`, `threadSort.ts`,
//! `threadInbox.ts`): strings compared as plain text, a smaller key lists higher. A thread nobody
//! arranged takes a key from its time, in a tier ahead of every arranged key.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use crate::thread_list::{field, group_id};
use crate::time::parse_iso_ms;

const LEADING_TIER: &str = "0";
const IMPLIED_WIDTH: u32 = 10;
const IMPLIED_MAX: i64 = 26_i64.pow(IMPLIED_WIDTH) - 1;
const CLOCK_SKEW_MS: i64 = 60_000;

fn millis(iso: &str) -> i64 {
    parse_iso_ms(iso).unwrap_or(0)
}

fn own_key(thread: &ThreadShell, name: &str) -> Option<String> {
    Some(field(thread, name).to_owned()).filter(|key| !key.is_empty())
}

/// `activeOrderKeyAt`: later times give smaller keys.
fn key_at(ms: i64) -> String {
    let mut value = IMPLIED_MAX - ms.clamp(0, IMPLIED_MAX);
    let mut digits = Vec::new();
    for _ in 0..IMPLIED_WIDTH {
        digits.push(b'a' + (value % 26) as u8);
        value /= 26;
    }
    let digits: String = digits.into_iter().rev().map(char::from).collect();
    // A trailing "a" would leave no room to place a thread directly above this one.
    format!("{LEADING_TIER}{digits}n")
}

/// `isValidPinOrderKey`. A key ending in "a" would leave no room right before it.
fn valid(key: &str) -> bool {
    let digits = key.strip_prefix(LEADING_TIER).unwrap_or(key);
    !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_lowercase())
        && !digits.ends_with('a')
}

/// `pinOrderMidpoint`: between two valid digit strings, "" being the open end on either side.
fn midpoint(a: &str, b: &str) -> String {
    if !b.is_empty() {
        let digit = |at: usize| a.as_bytes().get(at).copied().unwrap_or(b'a');
        let same = (0..b.len())
            .take_while(|at| digit(*at) == b.as_bytes()[*at])
            .count();
        if same > 0 {
            return format!(
                "{}{}",
                &b[..same],
                midpoint(a.get(same..).unwrap_or_default(), &b[same..])
            );
        }
    }
    let low = a.bytes().next().map_or(0, |byte| byte - b'a');
    let high = b.bytes().next().map_or(26, |byte| byte - b'a');
    if high - low > 1 {
        char::from(b'a' + (low + high).div_ceil(2)).to_string()
    } else if b.len() > 1 {
        b[..1].to_owned()
    } else {
        let rest = midpoint(a.get(1..).unwrap_or_default(), "");
        format!("{}{rest}", char::from(b'a' + low))
    }
}

/// `pinOrderKeyBetween`: a key strictly between two neighbours, `None` being the section's end.
/// None when the neighbours' keys are corrupt or out of order.
pub fn between(before: Option<&str>, after: Option<&str>) -> Option<String> {
    let (a, b) = (before.unwrap_or_default(), after.unwrap_or_default());
    if (!a.is_empty() && !valid(a)) || (!b.is_empty() && !valid(b)) || (!b.is_empty() && a >= b) {
        return None;
    }
    let bare = |key: &str| {
        key.strip_prefix(LEADING_TIER)
            .unwrap_or_default()
            .to_owned()
    };
    Some(if b.starts_with(LEADING_TIER) {
        format!("{LEADING_TIER}{}", midpoint(&bare(a), &bare(b)))
    } else if a.starts_with(LEADING_TIER) {
        format!("{LEADING_TIER}{}", midpoint(&bare(a), ""))
    } else {
        midpoint(a, b)
    })
}

/// `topOfPinnedRunOrderKey`: places a newly pinned thread first. None when the first key is
/// corrupt; the pin then goes out without a key.
pub fn top_pin_key<'a>(pinned: impl Iterator<Item = &'a ThreadShell>) -> Option<String> {
    let first = pinned
        .filter_map(|thread| own_key(thread, "pinOrderKey"))
        .min();
    between(None, first.as_deref())
}

/// The keys that order a section, by thread; `None` for a thread without one.
pub type Keys = HashMap<ThreadId, Option<String>>;

pub fn pinned_keys<'a>(threads: impl Iterator<Item = &'a ThreadShell>) -> Keys {
    threads
        .map(|thread| (thread.id.clone(), own_key(thread, "pinOrderKey")))
        .collect()
}

/// The place above every thread that is in Active now.
pub fn active_top_key() -> String {
    key_at(crate::time::now_ms())
}

/// `orderKeysWithin`: `count` new keys in order between two threads. None when a neighbour has no
/// key, or the keys leave no room. `top` leaves space for later returns to Active.
pub fn keys_within(
    before: Option<&ThreadId>,
    after: Option<&ThreadId>,
    keys: &Keys,
    count: usize,
    top: Option<&str>,
) -> Option<Vec<String>> {
    let key_of = |id: Option<&ThreadId>| match id {
        Some(id) => keys.get(id).cloned().flatten().map(Some),
        None => Some(None),
    };
    let (before, after) = (key_of(before)?, key_of(after)?);
    let taken: HashSet<&str> = keys.values().flatten().map(String::as_str).collect();
    let mut lower = from_top(before, after.as_deref(), top);
    let mut within = Vec::with_capacity(count);
    while within.len() < count {
        let mut key = between(lower.as_deref(), after.as_deref())?;
        while taken.contains(key.as_str()) {
            key = between(Some(&key), after.as_deref())?;
        }
        lower = Some(key.clone());
        within.push(key);
    }
    Some(within)
}

fn from_top(before: Option<String>, after: Option<&str>, top: Option<&str>) -> Option<String> {
    before.or_else(|| {
        top.filter(|top| after.is_none_or(|after| *top < after))
            .map(str::to_owned)
    })
}

/// `generateSpreadPinOrderKeys`.
fn spread(count: usize) -> Vec<String> {
    let (mut width, mut space) = (2, 26 * 26);
    while space <= (count + 1) * 2 {
        width += 1;
        space *= 26;
    }
    (1..=count)
        .map(|at| {
            let mut value = (space * at * 2 + count + 1) / (2 * (count + 1));
            if value.is_multiple_of(26) {
                value += 1;
            }
            let mut digits = Vec::with_capacity(width);
            for _ in 0..width {
                digits.push(char::from(b'a' + (value % 26) as u8));
                value /= 26;
            }
            digits.into_iter().rev().collect()
        })
        .collect()
}

/// `planPinnedReorder`: the key that puts `moved` at its place in `order`, or keys for the rows
/// around it, or for them all, where its neighbours leave none.
pub fn plan_reorder(
    order: &[ThreadId],
    keys: &Keys,
    moved: &ThreadId,
    top: Option<&str>,
) -> Vec<(ThreadId, String)> {
    let listed: HashSet<&ThreadId> = order.iter().collect();
    let reserved: HashSet<&str> = keys
        .iter()
        .filter(|(id, _)| !listed.contains(id))
        .filter_map(|(_, key)| key.as_deref())
        .collect();
    let Some(at) = order.iter().position(|id| id == moved) else {
        return Vec::new();
    };
    let key_at = |at: usize| keys.get(&order[at]).cloned().flatten();
    let place = |before: Option<String>, after: Option<&str>| {
        let mut key = between(from_top(before, after, top).as_deref(), after)?;
        while reserved.contains(key.as_str()) {
            key = between(Some(&key), after)?;
        }
        Some(key)
    };
    let last = order.len() - 1;
    let before = (at > 0).then(|| key_at(at - 1));
    let after = (at < last).then(|| key_at(at + 1));
    if before != Some(None)
        && after != Some(None)
        && let Some(key) = place(before.clone().flatten(), after.clone().flatten().as_deref())
    {
        return vec![(moved.clone(), key)];
    }
    // Pins of separate machines can share a key; only the smaller side of that tie moves.
    if let (Some(Some(before)), Some(Some(after))) = (&before, &after)
        && before == after
    {
        let tied = |at: usize| key_at(at).as_ref() == Some(before);
        let (mut left, mut right) = (at - 1, at + 1);
        while left > 0 && tied(left - 1) {
            left -= 1;
        }
        while right < last && tied(right + 1) {
            right += 1;
        }
        let mut sides = [(left, at), (at, right)];
        if right - at < at - left {
            sides.reverse();
        }
        for (start, end) in sides {
            let mut lower = start.checked_sub(1).and_then(key_at);
            let upper = (end < last).then(|| key_at(end + 1)).flatten();
            let mut moves = Vec::new();
            for id in &order[start..=end] {
                let Some(key) = place(lower, upper.as_deref()) else {
                    break;
                };
                lower = Some(key.clone());
                moves.push((id.clone(), key));
            }
            if moves.len() == end - start + 1 {
                return moves;
            }
        }
    }
    let fresh = spread(order.len() + reserved.len())
        .into_iter()
        .filter(|key| !reserved.contains(key.as_str()));
    order
        .iter()
        .zip(fresh)
        .filter(|(id, key)| keys.get(*id).cloned().flatten().as_ref() != Some(key))
        .map(|(id, key)| (id.clone(), key))
        .collect()
}

/// `groupMemberKeys`: keys that hold each group at its first member's place. A member without its
/// own key lists below the members created before it and those moved before it was created.
/// `context` adds members in other sections, so one that leaves does not move its group.
fn member_keys<'a>(
    threads: &[&'a ThreadShell],
    context: &[&'a ThreadShell],
    grouped: bool,
    own: impl Fn(&ThreadShell, Option<i64>) -> Option<String>,
    first_key: impl Fn(&ThreadShell, i64) -> Option<String>,
    own_at: impl Fn(&ThreadShell) -> i64,
) -> HashMap<&'a ThreadId, Option<String>> {
    let mut groups: HashMap<&str, HashMap<&ThreadId, &ThreadShell>> = HashMap::new();
    for group in threads.iter().filter_map(|thread| group_id(thread)) {
        groups.entry(group).or_default();
    }
    if groups.is_empty() || !grouped {
        return HashMap::new();
    }
    for thread in context.iter().chain(threads) {
        if let Some(members) = group_id(thread).and_then(|group| groups.get_mut(group)) {
            members.insert(&thread.id, thread);
        }
    }
    let mut keys = HashMap::new();
    for members in groups.into_values() {
        let mut members: Vec<&ThreadShell> = members.into_values().collect();
        members.sort_by_key(|thread| (millis(&thread.created_at), &thread.id));
        let formed_at = members
            .get(1)
            .map_or(i64::MAX, |thread| millis(&thread.created_at));
        let first = members[0];
        let placed: Vec<(&ThreadId, String, i64)> = members
            .iter()
            .enumerate()
            .filter_map(|(index, thread)| {
                let key = own(thread, (index == 0).then_some(formed_at))?;
                Some((&thread.id, key, own_at(thread)))
            })
            .collect();
        let first_place = first_key(first, formed_at);
        let mut floor = if placed.iter().any(|row| row.0 == &first.id) {
            placed.iter().map(|row| row.1.clone()).min()
        } else {
            first_place.clone()
        };
        for (index, thread) in members.iter().enumerate() {
            let key = if index == 0 {
                first_place.clone()
            } else {
                own(thread, None)
            };
            let key = key.or_else(|| {
                let created_at = millis(&thread.created_at);
                let base = placed
                    .iter()
                    .filter(|row| row.2 < created_at)
                    .map(|row| row.1.clone())
                    .chain(floor.clone())
                    .max();
                floor = base.map(|base| format!("{base}n"));
                floor.clone()
            });
            keys.insert(&thread.id, key);
        }
    }
    keys
}

/// `sortPinnedThreadsByOrderKey`: arranged pins by key, then the rest, newest first.
pub fn sort_pinned(threads: &mut [&ThreadShell], grouped: bool) {
    let own = |thread: &ThreadShell| own_key(thread, "pinOrderKey");
    let members = member_keys(
        threads,
        threads,
        grouped,
        |thread, _| own(thread),
        |thread, _| own(thread),
        |_| i64::MIN,
    );
    let group_of = |thread: &ThreadShell| group_id(thread).filter(|_| grouped).map(str::to_owned);
    let key_of = |thread: &ThreadShell| {
        members
            .get(&thread.id)
            .cloned()
            .unwrap_or_else(|| own(thread))
    };
    // A group's keyless members list oldest first at its oldest member's place.
    let mut group_times: HashMap<String, i64> = HashMap::new();
    for thread in threads.iter().filter(|thread| key_of(thread).is_none()) {
        if let Some(group) = group_of(thread) {
            let created_at = millis(&thread.created_at);
            let time = group_times.entry(group).or_insert(i64::MAX);
            *time = created_at.min(*time);
        }
    }
    threads.sort_by_cached_key(|thread| match key_of(thread) {
        Some(key) => (false, key, Reverse(0), String::new(), 0, thread.id.clone()),
        None => {
            let created_at = millis(&thread.created_at);
            let group = group_of(thread).unwrap_or_default();
            let place = group_times.get(&group).copied().unwrap_or(created_at);
            let id = thread.id.clone();
            (true, String::new(), Reverse(place), group, created_at, id)
        }
    });
}

/// `sortInboxThreadsByReturn`.
pub fn sort_active(threads: &mut [&ThreadShell], context: &[&ThreadShell], grouped: bool) {
    let keys = active_keys(threads, context, grouped);
    threads.sort_by_cached_key(|thread| (keys.get(&thread.id).cloned(), thread.id.clone()));
}

/// `activeSortKeys`: the thread that last came back first, unless a user placed it since. A
/// group stays at its first thread's place and does not follow its members' runs.
pub fn active_keys(
    threads: &[&ThreadShell],
    context: &[&ThreadShell],
    grouped: bool,
) -> HashMap<ThreadId, String> {
    let anchor =
        |thread: &ThreadShell| millis(&thread.created_at).max(millis(field(thread, "unsettledAt")));
    let last_run = |thread: &ThreadShell| {
        millis(field(thread, "latestRunRequestedAt"))
            .max(millis(field(thread, "latestRunCompletedAt")))
    };
    let ordered_at = |thread: &ThreadShell| parse_iso_ms(field(thread, "activeOrderAt"));
    let arranged = |thread: &ThreadShell, returned_at: i64| {
        let ordered_at = ordered_at(thread).filter(|at| returned_at <= *at)?;
        // A later return must beat a place that sorts into the future.
        Some(own_key(thread, "activeOrderKey")?.max(key_at(ordered_at + CLOCK_SKEW_MS)))
    };
    // A first thread's return before its group formed counts; a later one does not move the group.
    let placed_at = |thread: &ThreadShell, formed_at: Option<i64>| {
        anchor(thread).max(formed_at.map_or(0, |formed_at| last_run(thread).min(formed_at)))
    };
    let members = member_keys(
        threads,
        context,
        grouped,
        |thread, formed_at| arranged(thread, placed_at(thread, formed_at)),
        |thread, formed_at| {
            let at = placed_at(thread, Some(formed_at));
            Some(arranged(thread, at).unwrap_or_else(|| key_at(at)))
        },
        |thread| ordered_at(thread).unwrap_or(i64::MIN),
    );
    let key_of = |thread: &ThreadShell| {
        let key = members.get(&thread.id).cloned().flatten();
        key.unwrap_or_else(|| {
            let at = anchor(thread).max(last_run(thread));
            arranged(thread, at).unwrap_or_else(|| key_at(at))
        })
    };
    threads
        .iter()
        .map(|thread| (thread.id.clone(), key_of(thread)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_match_the_web() {
        let between = |a: &str, b: &str| {
            let end = |key: &str| (!key.is_empty()).then(|| key.to_owned());
            between(end(a).as_deref(), end(b).as_deref()).unwrap_or_default()
        };
        for (a, b, key) in [
            ("", "n", "h"),
            ("", "b", "an"),
            ("", "bn", "b"),
            ("", "an", "ah"),
            ("n", "", "u"),
            ("b", "c", "bn"),
            ("bn", "c", "bu"),
            ("b", "bn", "bh"),
            ("0zzn", "b", "0zzu"),
            ("0abn", "0abt", "0abq"),
            ("0zzzzn", "", "0zzzzu"),
            ("c", "b", ""),
            ("ba", "c", ""),
        ] {
            assert_eq!(between(a, b), key, "between {a:?} and {b:?}");
        }
        assert_eq!(spread(5), ["ej", "ir", "nb", "rj", "vr"]);
        assert_eq!(key_at(0), "0zzzzzzzzzzn");
        assert!(key_at(2) < key_at(1));
        assert!(key_at(0).as_str() < "ag");
    }

    #[test]
    fn a_reorder_writes_as_few_keys_as_the_web() {
        let plan = |keys: &[(&str, Option<&str>)]| {
            let keys = keys
                .iter()
                .map(|(id, key)| ((*id).into(), key.map(str::to_owned)))
                .collect();
            plan_reorder(
                &["a".into(), "m".into(), "b".into()],
                &keys,
                &"m".into(),
                None,
            )
        };
        let write = |id: &str, key: &str| (id.into(), key.to_owned());
        let (h, n) = (Some("h"), Some("n"));
        assert_eq!(
            plan(&[("a", h), ("m", Some("z")), ("b", n)]),
            [write("m", "k")]
        );
        assert_eq!(
            plan(&[("a", h), ("m", None), ("b", h)]),
            [write("a", "e"), write("m", "g")]
        );
        assert_eq!(
            plan(&[("a", None), ("m", None), ("b", h), ("x", Some("t"))]),
            [write("a", "ff"), write("m", "kk"), write("b", "pq")]
        );
    }
}
