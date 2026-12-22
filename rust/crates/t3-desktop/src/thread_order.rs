//! Order keys of the Pinned and Active sections (`shared/pinOrderKey.ts`, `threadSort.ts`,
//! `threadInbox.ts`): strings compared as plain text, a smaller key lists higher. A thread nobody
//! arranged takes a key from its time, in a tier ahead of every arranged key.

use std::cmp::Reverse;
use std::collections::HashMap;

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

/// `pinOrderMidpoint("", b)`: a key between the top and `b`.
fn above(b: &str) -> String {
    let same = b.bytes().take_while(|byte| *byte == b'a').count();
    let rest = &b[same..];
    let Some(first) = rest.bytes().next() else {
        return format!("{}n", &b[..same]);
    };
    let digit = first - b'a';
    let middle = if digit > 1 {
        char::from(b'a' + digit.div_ceil(2)).to_string()
    } else if rest.len() > 1 {
        char::from(first).to_string()
    } else {
        "an".to_owned()
    };
    format!("{}{middle}", &b[..same])
}

/// `topOfPinnedRunOrderKey`: places a newly pinned thread first. None when the first key is
/// corrupt; the pin then goes out without a key.
pub fn top_pin_key<'a>(pinned: impl Iterator<Item = &'a ThreadShell>) -> Option<String> {
    let first = pinned
        .filter_map(|thread| own_key(thread, "pinOrderKey"))
        .min();
    let Some(first) = first else {
        return Some("n".to_owned());
    };
    let (tier, digits) = match first.strip_prefix(LEADING_TIER) {
        Some(digits) => (LEADING_TIER, digits),
        None => ("", first.as_str()),
    };
    let valid = !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_lowercase())
        && !digits.ends_with('a');
    valid.then(|| format!("{tier}{}", above(digits)))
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

/// `sortInboxThreadsByReturn`: the thread that last came back first, unless a user placed it
/// since. A group stays at its first thread's place and does not follow its members' runs.
pub fn sort_active(threads: &mut [&ThreadShell], context: &[&ThreadShell], grouped: bool) {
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
    threads.sort_by_cached_key(|thread| {
        let key = members.get(&thread.id).cloned().flatten();
        let key = key.unwrap_or_else(|| {
            let at = anchor(thread).max(last_run(thread));
            arranged(thread, at).unwrap_or_else(|| key_at(at))
        });
        (key, thread.id.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_match_the_web() {
        assert_eq!(above("n"), "h");
        assert_eq!(above("b"), "an");
        assert_eq!(above("bn"), "b");
        assert_eq!(above("an"), "ah");
        assert_eq!(key_at(0), "0zzzzzzzzzzn");
        assert!(key_at(2) < key_at(1));
        assert!(key_at(0).as_str() < "ag");
    }
}
