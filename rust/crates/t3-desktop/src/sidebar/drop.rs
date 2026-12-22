//! Where a dragged sidebar row lands and what the drop writes (`Sidebar.logic.ts`:
//! `resolveSidebarDropTarget`, `planSidebarThreadDrop`, `planSidebarGroupMove`).

use t3_client::t3_protocol::common::ThreadId;

use super::Section;
use crate::thread_order::{self, Keys};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    PinnedLabel,
    /// Ends Pinned and starts Active.
    ActiveLabel,
    ActiveHint,
    /// The header of Working, Snoozed or Settled.
    Shelf(Section),
    SettledHint,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Marker(Marker),
    /// A group's heading; its members follow it.
    Group {
        group: String,
        section: Section,
        folded: bool,
    },
    Thread {
        id: ThreadId,
        section: Section,
        group: Option<String>,
        /// A member of a folded group, which draws no row.
        hidden: bool,
    },
}

impl Item {
    fn group(&self) -> Option<&str> {
        match self {
            Self::Marker(_) => None,
            Self::Group { group, .. } => Some(group),
            Self::Thread { group, .. } => group.as_deref(),
        }
    }

    pub fn thread(&self) -> Option<&ThreadId> {
        match self {
            Self::Thread { id, .. } => Some(id),
            _ => None,
        }
    }

    pub fn member_of(&self, of: &str) -> bool {
        matches!(self, Self::Thread { group: Some(group), .. } if group == of)
    }

    fn loose(&self) -> bool {
        matches!(self, Self::Thread { group: None, .. })
    }

    fn is_hint(&self) -> bool {
        matches!(self, Self::Marker(Marker::ActiveHint | Marker::SettledHint))
    }
}

/// How many items a drag of `items[at]` carries: a heading takes its members along.
pub fn block_len(items: &[Item], at: usize) -> usize {
    match &items[at] {
        Item::Group { group, .. } => {
            let members = items[at + 1..].iter();
            1 + members.take_while(|item| item.member_of(group)).count()
        }
        _ => 1,
    }
}

#[derive(Debug)]
pub struct Target {
    pub section: Section,
    /// The list as the drop leaves it, and where the dragged row is in it.
    pub items: Vec<Item>,
    pub at: usize,
    /// The group the dropped thread ends in.
    pub group: Option<String>,
    /// The threads whose keys bound the dropped rows, set when the section lists a group: a
    /// group takes the place of its first member, so the rows beside the drop are not always it.
    bounds: Option<(Option<ThreadId>, Option<ThreadId>)>,
    /// The member that becomes first in the dragged thread's group once the thread moves.
    heir: Option<ThreadId>,
    /// The members listed above the dropped thread in the group it ends in.
    above: Vec<ThreadId>,
    joins: bool,
    stays: bool,
}

fn section_at(items: &[Item], at: usize) -> Section {
    let marks = items[..at].iter().rev();
    marks
        .filter_map(|item| match item {
            Item::Marker(Marker::ActiveLabel) => Some(Section::Active),
            Item::Marker(Marker::Shelf(section)) => Some(*section),
            _ => None,
        })
        .next()
        .unwrap_or(Section::Pinned)
}

fn order(items: &[Item], section: Section) -> Vec<ThreadId> {
    items
        .iter()
        .enumerate()
        .filter(|(at, _)| section_at(items, *at) == section)
        .filter_map(|(_, item)| item.thread().cloned())
        .collect()
}

/// The first member of the unit at `at`: the row itself, or the first member of its group.
fn lead(
    items: &[Item],
    at: Option<usize>,
    back: bool,
    section: Section,
    grouped: bool,
) -> Option<ThreadId> {
    let at = at?;
    let item = items.get(at)?;
    let next = || {
        let at = if back {
            at.checked_sub(1)
        } else {
            Some(at + 1)
        };
        lead(items, at, back, section, grouped)
    };
    if matches!(item, Item::Marker(_)) {
        // The Pinned label and the hints sit inside a section, before its rows.
        let inside = item.is_hint() || *item == Item::Marker(Marker::PinnedLabel);
        return if inside { next() } else { None };
    }
    // In Active, a unit is bounded only by units of its own kind.
    if section == Section::Active && item.loose() == grouped {
        return next();
    }
    let Some(group) = item.group() else {
        return item.thread().cloned();
    };
    let mut first = at;
    while first > 0 && items[first - 1].member_of(group) {
        first -= 1;
    }
    if matches!(item, Item::Group { .. }) {
        first += 1;
    }
    // A heading that lost its only member to this drag has no unit.
    match items.get(first).filter(|item| item.member_of(group)) {
        Some(member) => member.thread().cloned(),
        None => next(),
    }
}

/// Where a drag of `items[active]` over `items[over]` puts it. A thread dropped under a heading
/// or between members joins the group; anywhere else in Pinned or Active it leaves its own. A
/// heading moves with its members inside its section. In Active, groups list above ungrouped
/// threads, so a drop across that line is none.
pub fn target(items: &[Item], active: usize, over: usize) -> Option<Target> {
    let dragged = items.get(active)?;
    if matches!(dragged, Item::Marker(_)) {
        return None;
    }
    let len = block_len(items, active);
    let heading = matches!(dragged, Item::Group { .. });
    let block = &items[active..active + len];
    let mut rest = items[..active].to_vec();
    rest.extend_from_slice(&items[active + len..]);
    let down = over > active;
    let mut at = if down {
        active.max((over + 1).saturating_sub(len))
    } else {
        over
    };
    let at_is = |at: usize, group: &str| rest.get(at).is_some_and(|item| item.member_of(group));
    if heading {
        let host = at
            .checked_sub(1)
            .and_then(|at| rest[at].group())
            .filter(|host| at_is(at, host));
        if let Some(host) = host {
            if down {
                while at_is(at, host) {
                    at += 1;
                }
            } else {
                while at > 0 && at_is(at - 1, host) {
                    at -= 1;
                }
                at -= 1;
            }
        }
    } else {
        match &items[over] {
            // A folded heading takes the drop, whichever member the open thread leaves visible.
            Item::Group { group, folded, .. } if !down => {
                let empty = !items
                    .get(over + 1)
                    .is_some_and(|item| item.member_of(group));
                if *folded || empty {
                    at += 1;
                }
            }
            // Below a folded group's visible row, the drop lands past the rows it hides.
            Item::Thread {
                group: Some(group), ..
            } if down => {
                while matches!(rest.get(at), Some(Item::Thread { group: Some(of), hidden: true, .. }) if of == group)
                {
                    at += 1;
                }
            }
            _ => {}
        }
    }
    let mut moved = rest[..at].to_vec();
    moved.extend_from_slice(block);
    moved.extend_from_slice(&rest[at..]);
    let section = section_at(&moved, at);
    if matches!(section, Section::Working | Section::Snoozed) {
        return None;
    }
    let source = match dragged {
        Item::Group { section, .. } | Item::Thread { section, .. } => *section,
        Item::Marker(_) => return None,
    };
    if heading && (section != source || section == Section::Settled) {
        return None;
    }
    let end = at + len;
    let before = at.checked_sub(1).and_then(|at| moved.get(at));
    let after = moved.get(end);
    let own = dragged.group();
    let after_in = |group: &str| after.is_some_and(|item| item.member_of(group));
    let group = if heading || section == Section::Settled || over == active {
        own
    } else {
        match before {
            Some(Item::Group { group, .. }) => Some(group.as_str()),
            Some(Item::Thread {
                group: Some(group), ..
            }) if after_in(group) || own == Some(group) => Some(group.as_str()),
            _ => None,
        }
    };
    let below = moved[end..]
        .iter()
        .enumerate()
        .find(|(index, item)| match item {
            Item::Marker(_) => !item.is_hint(),
            Item::Thread { .. } => true,
            Item::Group { group, .. } => moved
                .get(end + index + 1)
                .is_some_and(|item| item.member_of(group)),
        });
    let crosses = match group {
        None => below.is_some_and(|(_, item)| item.group().is_some()),
        Some(_) => before.is_some_and(Item::loose),
    };
    if section == Section::Active && crosses {
        return None;
    }
    let joins = !heading && group.is_some();
    let heir = match (own, items.get(active + 1)) {
        (Some(own), Some(next))
            if !heading
                && active > 0
                && matches!(items[active - 1], Item::Group { .. })
                && next.member_of(own)
                && !(group == Some(own) && matches!(before, Some(Item::Group { .. }))) =>
        {
            next.thread().cloned()
        }
        _ => None,
    };
    let mut top = at;
    if let Some(group) = group.filter(|_| joins) {
        while top > 0 && moved[top - 1].member_of(group) {
            top -= 1;
        }
    }
    let above = moved[top..at]
        .iter()
        .filter_map(|item| item.thread().cloned())
        .collect();
    let lists_group = own.is_some()
        || moved.iter().enumerate().any(|(at, item)| {
            matches!(item, Item::Group { .. }) && section_at(&moved, at) == section
        });
    let bounds = (lists_group && section != Section::Settled).then(|| {
        let grouped = group.is_some();
        let upper = match before {
            Some(Item::Thread { id, .. }) if joins => Some(id.clone()),
            _ => lead(
                &moved,
                at.checked_sub(if joins { 2 } else { 1 }),
                true,
                section,
                grouped,
            ),
        };
        let lower = match group.filter(|_| joins) {
            Some(group) => after
                .filter(|item| item.member_of(group))
                .and_then(|item| item.thread().cloned()),
            None => lead(&moved, Some(end), false, section, grouped),
        };
        (upper, lower)
    });
    Some(Target {
        section,
        at,
        group: group.map(str::to_owned),
        bounds,
        heir,
        above,
        joins,
        stays: at == active && group == own,
        items: moved,
    })
}

/// What a drop does to the sections and their order. The caller adds a change of group.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Only the group can change.
    Keep,
    ReorderPinned(Vec<(ThreadId, String)>),
    Pin {
        key: Option<String>,
        others: Vec<(ThreadId, String)>,
    },
    MoveActive {
        keys: Vec<(ThreadId, String)>,
        unpin: bool,
        unsettle: bool,
        unsnooze: bool,
    },
    Settle,
}

/// What the plans read of the threads.
pub struct Sections<'a> {
    pub items: &'a [Item],
    pub pinned: &'a Keys,
    pub active: &'a Keys,
}

impl Sections<'_> {
    fn keys(&self, section: Section) -> &Keys {
        if section == Section::Pinned {
            self.pinned
        } else {
            self.active
        }
    }

    fn top(section: Section) -> Option<String> {
        (section == Section::Active).then(thread_order::active_top_key)
    }

    /// `planSidebarGroupMove`: new keys in a row for `members`, so the group stays one block.
    pub fn move_group(&self, target: &Target, members: &[ThreadId]) -> Option<Plan> {
        if order(self.items, target.section) == order(&target.items, target.section) {
            return None;
        }
        let (before, after) = target.bounds.as_ref()?;
        let keys = thread_order::keys_within(
            before.as_ref(),
            after.as_ref(),
            self.keys(target.section),
            members.len(),
            Self::top(target.section).as_deref(),
        )?;
        let keys = members.iter().cloned().zip(keys).collect();
        Some(if target.section == Section::Pinned {
            Plan::ReorderPinned(keys)
        } else {
            Plan::MoveActive {
                keys,
                unpin: false,
                unsettle: false,
                unsnooze: false,
            }
        })
    }

    /// `planSidebarThreadDrop`, with the group rules of `planDrop`. `pinned` is whether the
    /// thread itself is, which a member of a pinned group need not be.
    pub fn move_thread(&self, active: usize, target: &Target, pinned: bool) -> Option<Plan> {
        let Item::Thread {
            id,
            section: listed,
            group: own,
            ..
        } = &self.items[active]
        else {
            return None;
        };
        let source = if *listed == Section::Pinned && !pinned {
            Section::Active
        } else {
            *listed
        };
        if source == Section::Working || target.stays {
            return None;
        }
        let same_order = order(self.items, target.section) == order(&target.items, target.section);
        let regroups = target.group != *own && matches!(listed, Section::Pinned | Section::Active);
        // Only a drop that keeps the order and the group's first place changes a group alone.
        let keep = || {
            (regroups && target.section == source && target.heir.is_none() && same_order)
                .then_some(Plan::Keep)
        };
        if target.section == Section::Settled {
            return (source != Section::Settled).then_some(Plan::Settle);
        }
        if source == target.section && target.heir.is_none() && same_order {
            return keep();
        }
        let Some(keys) = self.arrange(id, source, target) else {
            return keep();
        };
        if target.section == Section::Active {
            return Some(Plan::MoveActive {
                keys,
                unpin: pinned,
                unsettle: source == Section::Settled,
                unsnooze: source == Section::Snoozed,
            });
        }
        if source == Section::Pinned {
            return if keys.is_empty() {
                keep()
            } else {
                Some(Plan::ReorderPinned(keys))
            };
        }
        let key = keys
            .iter()
            .find(|(of, _)| of == id)
            .map(|(_, key)| key.clone());
        // A pin with no key goes to the top of Pinned, and the thread's group would go with it.
        if key.is_none() && (*listed == Section::Pinned || target.group.is_some()) {
            return None;
        }
        let others = keys.into_iter().filter(|(of, _)| of != id).collect();
        Some(Plan::Pin { key, others })
    }

    fn arrange(
        &self,
        id: &ThreadId,
        source: Section,
        target: &Target,
    ) -> Option<Vec<(ThreadId, String)>> {
        let keys = self.keys(target.section);
        let key_of = |id: &ThreadId| keys.get(id).cloned().flatten();
        let order = order(&target.items, target.section);
        let top = Self::top(target.section);
        let Some((before, after)) = &target.bounds else {
            return Some(thread_order::plan_reorder(&order, keys, id, top.as_deref()));
        };
        let in_pinned = target.section == Section::Pinned;
        // A group sits at its first member. The next member takes that key, so the group stays
        // put; in Pinned the key also pins it.
        let mut heir = target
            .heir
            .clone()
            .filter(|heir| source == target.section && (in_pinned || key_of(heir).is_some()))
            .zip(key_of(id));
        if let Some((heir, key)) = heir.as_mut().filter(|_| in_pinned) {
            // A row beside the group can hold the same key, which orders by thread id; the heir
            // takes a key on its own side.
            let tied = |rows: &[ThreadId]| {
                let mut others = rows.iter().filter(|row| *row != id && *row != heir);
                others.any(|row| key_of(row).as_ref() == Some(key))
            };
            let at = order.iter().position(|row| row == heir)?;
            let sides = (tied(&order[..at]), tied(&order[at + 1..]));
            let all = || keys.values().flatten();
            *key = match sides {
                (false, false) => key.clone(),
                (true, true) => return None,
                (true, false) => {
                    let upper = all().filter(|other| **other > *key).min();
                    thread_order::between(Some(key), upper.map(String::as_str))?
                }
                (false, true) => {
                    let lower = all().filter(|other| **other < *key).max();
                    thread_order::between(lower.map(String::as_str), Some(key))?
                }
            };
        }
        let mut placed = keys.clone();
        if let Some((heir, key)) = &heir {
            placed.insert(heir.clone(), Some(key.clone()));
        }
        let keyless = |id: &ThreadId| placed.get(id).cloned().flatten().is_none();
        // A pinned group lists its members with no key last. Each one above the drop takes a
        // key, so the thread can list below it.
        let above: &[ThreadId] = if in_pinned && target.joins {
            &target.above
        } else {
            &[]
        };
        let from = above.iter().position(keyless);
        let run: Vec<ThreadId> = above[from.unwrap_or(above.len())..]
            .iter()
            .chain([id])
            .cloned()
            .collect();
        let open = from.is_some_and(|from| from > 0)
            || (in_pinned && target.joins && after.as_ref().is_some_and(keyless));
        let written = match from {
            Some(0) => None,
            _ => thread_order::keys_within(
                from.map_or(before.as_ref(), |from| Some(&above[from - 1])),
                after.as_ref().filter(|_| !open),
                &placed,
                run.len(),
                top.as_deref(),
            ),
        };
        match written {
            Some(written) => {
                let mut moved: Vec<_> = run.into_iter().zip(written).collect();
                let own = moved.pop()?;
                Some([own].into_iter().chain(heir).chain(moved).collect())
            }
            // With no key to write, a thread that changes section takes that section's default.
            None => (source != target.section).then(Vec::new),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, section: Section, group: Option<&str>) -> Item {
        Item::Thread {
            id: id.into(),
            section,
            group: group.map(str::to_owned),
            hidden: false,
        }
    }

    /// Pinned `p`; a group `g` of `a` and `b`, then `c` and `d` in Active; nothing settled.
    fn list() -> Vec<Item> {
        vec![
            Item::Marker(Marker::PinnedLabel),
            thread("p", Section::Pinned, None),
            Item::Marker(Marker::ActiveLabel),
            Item::Group {
                group: "g".into(),
                section: Section::Active,
                folded: false,
            },
            thread("a", Section::Active, Some("g")),
            thread("b", Section::Active, Some("g")),
            thread("c", Section::Active, None),
            thread("d", Section::Active, None),
            Item::Marker(Marker::Shelf(Section::Settled)),
            Item::Marker(Marker::SettledHint),
        ]
    }

    fn drop(active: usize, over: usize) -> Option<(Target, Option<Plan>)> {
        let items = list();
        let keys = |rows: &[(&str, &str)]| -> Keys {
            let row = |(id, key): &(&str, &str)| (ThreadId::from(*id), Some((*key).to_owned()));
            rows.iter().map(row).collect()
        };
        let pinned = keys(&[("p", "n")]);
        let active_keys = keys(&[("a", "b"), ("b", "d"), ("c", "f"), ("d", "h")]);
        let target = target(&items, active, over)?;
        let sections = Sections {
            items: &items,
            pinned: &pinned,
            active: &active_keys,
        };
        let plan = sections.move_thread(active, &target, active == 1);
        Some((target, plan))
    }

    #[test]
    fn a_reorder_writes_one_key_between_its_neighbours() {
        let (target, plan) = drop(7, 6).unwrap();
        assert_eq!((target.section, target.group), (Section::Active, None));
        let Some(Plan::MoveActive { keys, unpin, .. }) = plan else {
            panic!("{plan:?}");
        };
        assert!(!unpin);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, ThreadId::from("d"));
        assert!(keys[0].1.as_str() < "f", "{keys:?}");
    }

    #[test]
    fn a_drop_between_members_joins_and_one_across_the_groups_is_refused() {
        let (target, plan) = drop(7, 5).unwrap();
        assert_eq!(target.group.as_deref(), Some("g"));
        let Some(Plan::MoveActive { keys, .. }) = plan else {
            panic!("{plan:?}");
        };
        assert!(("b".."d").contains(&keys[0].1.as_str()), "{keys:?}");
        assert!(drop(7, 3).is_none(), "ungrouped rows list below groups");
        let (target, plan) = drop(5, 6).unwrap();
        assert_eq!(target.group, None);
        assert!(matches!(plan, Some(Plan::MoveActive { keys, .. }) if keys[0].0 == "b"));
    }

    #[test]
    fn a_drop_in_another_section_pins_unpins_or_settles() {
        let (target, plan) = drop(7, 1).unwrap();
        assert_eq!(target.section, Section::Pinned);
        assert!(matches!(plan, Some(Plan::Pin { key: Some(key), .. }) if key.as_str() < "n"));
        let (_, plan) = drop(1, 6).unwrap();
        assert!(matches!(plan, Some(Plan::MoveActive { unpin: true, .. })));
        assert_eq!(drop(6, 9).unwrap().1, Some(Plan::Settle));
        assert_eq!(drop(6, 6).unwrap().1, None);
    }

    #[test]
    fn a_heading_takes_its_members_and_stays_in_its_section() {
        assert_eq!(block_len(&list(), 3), 3);
        assert!(drop(3, 1).is_none());
    }
}
