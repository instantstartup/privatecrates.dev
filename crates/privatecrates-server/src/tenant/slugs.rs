//! Which organisation serves each registry name (slug). An organisation's settings name the slug it asks for; the
//! holders in our records (`Records::slug_holders`) decide which organisation has it, whatever order organisations
//! load in and however often the server restarts.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use time::OffsetDateTime;

use super::Tenant;
use crate::records::{Holder, HolderChange, Lapse};

/// How many calendar years a registry name stays held after its holder stops using PrivateCrates (SPEC §10.1): then
/// the holder's record is deleted and the name is free.
const KEPT_AFTER_LEAVING_YEARS: i32 = 6;

/// An organisation that loaded, naming the slug in its settings, with when it installed the storage App.
pub(super) struct Claimant {
    pub tenant: Arc<Tenant>,
    pub installed_at: OffsetDateTime,
}

impl Claimant {
    /// Lower is earlier: when the storage App was installed, then its installation ID, which GitHub hands out in
    /// order.
    fn installed(&self) -> (OffsetDateTime, u64) {
        (self.installed_at, self.tenant.storage_installation)
    }

    fn org_id(&self) -> u64 {
        self.tenant.org_id
    }
}

/// What [`assign_slugs`] decided.
pub(super) struct Assigned {
    /// The tenant serving each slug.
    pub served: HashMap<String, Arc<Tenant>>,
    /// The holders to record before serving, in order.
    pub changes: Vec<HolderChange>,
    /// The organisation holding each slug once `changes` are recorded.
    pub holders: HashMap<String, u64>,
}

/// Which claimant serves each slug, given the recorded `holders` (slug → organisation ID):
/// - a held slug is served only to its holder, and only while the holder's settings name it;
/// - a slug nobody holds goes to the claimant that installed the storage App first, whatever order the claimants
///   come in, and it becomes that organisation's;
/// - an organisation's hold moves to another slug only when its own settings name that slug and it gets it; the slug
///   it held is then free for others.
///
/// Every other claimant is refused, and logged by organisation ID.
pub(super) fn assign_slugs(holders: &HashMap<String, u64>, claimants: Vec<Claimant>) -> Assigned {
    let loaded: HashSet<u64> = claimants.iter().map(Claimant::org_id).collect();
    // By slug, so that the changes come out in one order whatever order the claimants came in.
    let mut claims: BTreeMap<String, Vec<Claimant>> = BTreeMap::new();
    for claimant in claimants {
        claims
            .entry(claimant.tenant.slug.clone())
            .or_default()
            .push(claimant);
    }
    let mut served = HashMap::new();
    let mut free = Vec::new();
    // Held slugs whose holder loaded naming another slug: free once the holder has that one.
    let mut leaving = Vec::new();
    for (slug, claimants) in claims {
        match holders.get(&slug).copied() {
            None => free.push((slug, claimants)),
            Some(holder) if claimants.iter().any(|c| c.org_id() == holder) => {
                serve(&mut served, slug, claimants, holder);
            }
            Some(holder) if loaded.contains(&holder) => leaving.push((holder, slug, claimants)),
            Some(holder) => refuse(&claimants, holder),
        }
    }
    let mut changes = Vec::new();
    let mut moved = HashSet::new();
    // Each round decides the free slugs, which may free slugs their winners held: at most one round per slug.
    while !free.is_empty() {
        for (slug, claimants) in std::mem::take(&mut free) {
            let Some(winner) = claimants.iter().min_by_key(|c| c.installed()) else {
                continue;
            };
            let winner = winner.org_id();
            changes.push(HolderChange {
                slug: slug.clone(),
                org_id: winner,
            });
            moved.insert(winner);
            serve(&mut served, slug, claimants, winner);
        }
        let (freed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut leaving)
            .into_iter()
            .partition(|(holder, _, _)| moved.contains(holder));
        leaving = kept;
        free = freed
            .into_iter()
            .map(|(_, slug, claimants)| (slug, claimants))
            .collect();
    }
    for (holder, _, claimants) in leaving {
        refuse(&claimants, holder);
    }
    let mut holders = holders.clone();
    for change in &changes {
        holders.retain(|_, org_id| *org_id != change.org_id);
        holders.insert(change.slug.clone(), change.org_id);
    }
    Assigned {
        served,
        changes,
        holders,
    }
}

/// How the `holders`' use of PrivateCrates changed at `now`, given the organisations that have installed either App,
/// suspended or not (`present`):
/// - a holder that has left and is present again came back;
/// - a holder that is not present and had not left leaves now;
/// - a holder that left [`KEPT_AFTER_LEAVING_YEARS`] or more ago, and is still not present, is freed.
///
/// Each list is sorted by organisation ID.
pub(super) fn lapse(
    holders: &HashMap<String, Holder>,
    present: &HashSet<u64>,
    now: OffsetDateTime,
) -> Lapse {
    let mut lapse = Lapse::default();
    for holder in holders.values() {
        let org_id = holder.org_id;
        match (present.contains(&org_id), holder.left_at) {
            (true, Some(_)) => lapse.back.push(org_id),
            (true, None) => {}
            (false, None) => lapse.left.push(org_id),
            (false, Some(left_at)) => {
                if freed_at(left_at).is_some_and(|freed| now >= freed) {
                    lapse.freed.push(org_id);
                }
            }
        }
    }
    lapse.left.sort_unstable();
    lapse.back.sort_unstable();
    lapse.freed.sort_unstable();
    lapse
}

/// The organisation holding each slug once `freed` (sorted) are deleted.
pub(super) fn kept(holders: HashMap<String, Holder>, freed: &[u64]) -> HashMap<String, u64> {
    holders
        .into_iter()
        .filter(|(_, holder)| freed.binary_search(&holder.org_id).is_err())
        .map(|(slug, holder)| (slug, holder.org_id))
        .collect()
}

/// When a holder that left at `left_at` is freed: the same time of day, [`KEPT_AFTER_LEAVING_YEARS`] calendar years
/// on, 29 February becoming 28 February in a year without it. `None` when that is past the last date `time` can hold,
/// which never comes.
fn freed_at(left_at: OffsetDateTime) -> Option<OffsetDateTime> {
    let date = left_at.date();
    let year = date.year().checked_add(KEPT_AFTER_LEAVING_YEARS)?;
    let day = date.day().min(date.month().length(year));
    let freed = time::Date::from_calendar_date(year, date.month(), day).ok()?;
    Some(left_at.replace_date(freed))
}

/// Serves `slug` to `winner`, one of `claimants`, refusing the others.
fn serve(
    served: &mut HashMap<String, Arc<Tenant>>,
    slug: String,
    claimants: Vec<Claimant>,
    winner: u64,
) {
    for claimant in claimants {
        if claimant.org_id() == winner {
            served.insert(slug.clone(), claimant.tenant);
        } else {
            log::error!(org_id = claimant.org_id(), serving_org_id = winner; "organisation's slug is claimed by another; not serving it");
        }
    }
}

/// Serves `claimants`' slug to none of them: `holder` holds it, and is not serving it now.
fn refuse(claimants: &[Claimant], holder: u64) {
    for claimant in claimants {
        log::error!(org_id = claimant.org_id(), holder_org_id = holder; "organisation's slug is held by another; not serving it");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenant::tests::tenant;
    use time::macros::datetime;

    fn holder(org_id: u64, left_at: Option<OffsetDateTime>) -> Holder {
        Holder { org_id, left_at }
    }

    #[test]
    fn holder_who_leaves_is_kept_six_years_then_freed() {
        let left = datetime!(2026-03-10 12:00 UTC);
        let nobody = HashSet::new();
        let using = HashMap::from([
            ("c".to_owned(), holder(3, None)),
            ("a".to_owned(), holder(1, None)),
            ("b".to_owned(), holder(2, None)),
        ]);
        assert_eq!(
            lapse(&using, &nobody, left),
            Lapse {
                left: vec![1, 2, 3],
                ..Lapse::default()
            }
        );

        let gone = HashMap::from([("acme".to_owned(), holder(1, Some(left)))]);
        let claim = || vec![claimant(&(2, "acme", 0, 20))];
        // While the 6 years run nothing changes, and nobody else is served the name.
        let day_before = datetime!(2032-03-09 12:00 UTC);
        let kept_lapse = lapse(&gone, &nobody, day_before);
        assert_eq!(kept_lapse, Lapse::default());
        let assigned = assign_slugs(&kept(gone.clone(), &kept_lapse.freed), claim());
        assert!(assigned.served.is_empty());
        assert_eq!(assigned.holders, HashMap::from([("acme".to_owned(), 1)]));

        // At 6 years the record is freed, and another organisation naming the name gets it.
        let six_years = datetime!(2032-03-10 12:00 UTC);
        let freed = lapse(&gone, &nobody, six_years);
        assert_eq!(
            freed,
            Lapse {
                freed: vec![1],
                ..Lapse::default()
            }
        );
        let assigned = assign_slugs(&kept(gone, &freed.freed), claim());
        assert_eq!(assigned.served["acme"].org_id, 2);
        assert_eq!(assigned.holders, HashMap::from([("acme".to_owned(), 2)]));
    }

    #[test]
    fn holder_who_returns_is_cleared() {
        let left = datetime!(2026-03-10 12:00 UTC);
        let gone = HashMap::from([("acme".to_owned(), holder(1, Some(left)))]);
        // Even past the 6 years: a holder back before the discovery that would free it keeps its name.
        for now in [
            datetime!(2027-03-10 12:00 UTC),
            datetime!(2033-03-10 12:00 UTC),
        ] {
            assert_eq!(
                lapse(&gone, &HashSet::from([1]), now),
                Lapse {
                    back: vec![1],
                    ..Lapse::default()
                },
                "{now}"
            );
        }
    }

    #[test]
    fn present_holder_is_never_freed() {
        let now = datetime!(2126-03-10 12:00 UTC);
        let present = HashSet::from([1]);
        for left_at in [
            None,
            Some(datetime!(2026-03-10 12:00 UTC)),
            Some(datetime!(1990-01-01 0:00 UTC)),
        ] {
            let holders = HashMap::from([("acme".to_owned(), holder(1, left_at))]);
            let found = lapse(&holders, &present, now);
            assert!(found.freed.is_empty(), "{left_at:?}");
            assert!(found.left.is_empty(), "{left_at:?}");
        }
    }

    #[test]
    fn freed_at_handles_29_february() {
        let cases = [
            (
                datetime!(2028-02-29 10:30 UTC),
                datetime!(2034-02-28 10:30 UTC),
            ),
            (
                datetime!(2026-03-10 12:00 UTC),
                datetime!(2032-03-10 12:00 UTC),
            ),
            (
                datetime!(2026-02-28 0:00 UTC),
                datetime!(2032-02-28 0:00 UTC),
            ),
        ];
        for (left_at, freed) in cases {
            assert_eq!(freed_at(left_at), Some(freed), "{left_at}");
        }
    }

    /// A claimant: its organisation ID, the slug its settings name, how many seconds after the first installation it
    /// installed the storage App, and its installation ID.
    type Claim = (u64, &'static str, i64, u64);
    /// Slugs with the organisation each goes to.
    type Pairs = &'static [(&'static str, u64)];

    fn claimant(&(org_id, slug, after, installation): &Claim) -> Claimant {
        Claimant {
            tenant: Arc::new(Tenant {
                org_id,
                storage_installation: installation,
                ..tenant(slug)
            }),
            installed_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(after),
        }
    }

    /// Every order of `items`.
    fn orders<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.is_empty() {
            return vec![Vec::new()];
        }
        let mut all = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let first = rest.remove(i);
            for mut order in orders(&rest) {
                order.insert(0, first.clone());
                all.push(order);
            }
        }
        all
    }

    fn map(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
        pairs.iter().map(|&(s, o)| (s.to_owned(), o)).collect()
    }

    #[test]
    fn a_slug_goes_to_its_holder_or_else_to_the_first_installation() {
        // (case, holders, claims, served, holder changes in order)
        let cases: [(&str, Pairs, &[Claim], Pairs, Pairs); 10] = [
            (
                "one claim",
                &[],
                &[(1, "a", 0, 10)],
                &[("a", 1)],
                &[("a", 1)],
            ),
            (
                "the holder keeps its slug against one installed earlier",
                &[("a", 1)],
                &[(1, "a", 5, 20), (2, "a", 0, 10)],
                &[("a", 1)],
                &[],
            ),
            (
                "the holder keeps its slug against two",
                &[("a", 1)],
                &[(1, "a", 5, 20), (2, "a", 0, 10), (3, "a", 0, 5)],
                &[("a", 1)],
                &[],
            ),
            (
                "newcomers on a free slug: the first installation",
                &[],
                &[(2, "a", 1, 10), (3, "a", 0, 30)],
                &[("a", 3)],
                &[("a", 3)],
            ),
            (
                "newcomers installed at once: the lower installation ID",
                &[],
                &[(2, "a", 0, 30), (3, "a", 0, 10), (4, "a", 0, 20)],
                &[("a", 3)],
                &[("a", 3)],
            ),
            (
                "three newcomers on a free slug beside a held one",
                &[("b", 1)],
                &[
                    (1, "b", 9, 1),
                    (2, "a", 2, 2),
                    (3, "a", 1, 3),
                    (4, "a", 3, 4),
                ],
                &[("a", 3), ("b", 1)],
                &[("a", 3)],
            ),
            (
                "the holder naming another slug frees the old one",
                &[("a", 1)],
                &[(1, "b", 0, 10), (2, "a", 1, 20)],
                &[("a", 2), ("b", 1)],
                &[("b", 1), ("a", 2)],
            ),
            (
                "a held slug whose holder did not load is served to nobody else",
                &[("a", 1)],
                &[(2, "a", 0, 10), (3, "a", 1, 20)],
                &[],
                &[],
            ),
            (
                "a holder refused the slug it now names keeps the one it held, unserved",
                &[("a", 1)],
                &[(1, "b", 5, 50), (3, "b", 0, 30), (2, "a", 0, 20)],
                &[("b", 3)],
                &[("b", 3)],
            ),
            (
                "slugs freed in a chain",
                &[("a", 1), ("b", 2)],
                &[(1, "c", 0, 10), (2, "a", 0, 20), (3, "b", 0, 30)],
                &[("a", 2), ("b", 3), ("c", 1)],
                &[("c", 1), ("a", 2), ("b", 3)],
            ),
        ];
        for (case, holders, claims, served, changes) in cases {
            let holders: HashMap<String, u64> = map(holders).into_iter().collect();
            for order in orders(claims) {
                let context = format!("{case}, in the order {order:?}");
                let assigned = assign_slugs(&holders, order.iter().map(claimant).collect());
                let found: BTreeMap<String, u64> = assigned
                    .served
                    .iter()
                    .map(|(slug, t)| (slug.clone(), t.org_id))
                    .collect();
                assert_eq!(found, map(served), "{context}");
                let recorded: Vec<(&str, u64)> = assigned
                    .changes
                    .iter()
                    .map(|c| (c.slug.as_str(), c.org_id))
                    .collect();
                assert_eq!(recorded, changes, "{context}");
                let mut after = holders.clone();
                for c in &assigned.changes {
                    after.retain(|_, org_id| *org_id != c.org_id);
                    after.insert(c.slug.clone(), c.org_id);
                }
                assert_eq!(assigned.holders, after, "{context}");
            }
        }
    }
}
