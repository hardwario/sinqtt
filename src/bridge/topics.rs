//! Topic filters: matching, and which connection subscribes to which filter.
//!
//! When a message matches several subscriptions of a client, an MQTT 3.1.1 broker may
//! deliver one copy or one copy for each of them, and nothing in the copies tells them
//! apart. Mosquitto delivers several by default. [`SubscriptionPlan`] therefore makes sure
//! that no connection subscribes to two filters that can match the same topic.

use std::collections::BTreeMap;

/// QoS of the subscription of a point that does not set `qos`.
pub const DEFAULT_QOS: u8 = 1;

/// A topic filter to subscribe to, with the highest QoS the points using it ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub filter: String,
    pub qos: u8,
}

/// Which filters each connection to the broker subscribes to.
///
/// Usually there is one connection. A filter that another one covers (`a/+/t` and `a/#`)
/// needs no subscription. Filters that overlap only partly (`a/+/c` and `a/b/+`) go to
/// different connections, each of which then receives one copy of every message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionPlan {
    connections: Vec<Vec<Subscription>>,
    /// All filters of the points.
    filters: Vec<String>,
}

impl SubscriptionPlan {
    /// Plan the subscriptions for the topic filters of the points and their QoS.
    #[must_use]
    pub fn new<'a>(filters: impl IntoIterator<Item = (&'a str, u8)>) -> Self {
        // Sorted, so that the same configuration always gives the same connections.
        let mut unique: BTreeMap<&str, u8> = BTreeMap::new();
        for (filter, qos) in filters {
            let highest = unique.entry(filter).or_default();
            *highest = (*highest).max(qos);
        }

        let mut plan = Self {
            connections: Vec::new(),
            filters: unique.keys().map(ToString::to_string).collect(),
        };
        for (&filter, &own_qos) in &unique {
            if unique
                .keys()
                .any(|other| *other != filter && covers(other, filter))
            {
                continue;
            }
            let qos = unique
                .iter()
                .filter(|(other, _)| covers(filter, other))
                .map(|(_, qos)| *qos)
                .fold(own_qos, u8::max);
            let subscription = Subscription {
                filter: filter.to_string(),
                qos,
            };
            match plan
                .connections
                .iter_mut()
                .find(|connection| connection.iter().all(|s| !overlaps(&s.filter, filter)))
            {
                Some(connection) => connection.push(subscription),
                None => plan.connections.push(vec![subscription]),
            }
        }
        plan
    }

    /// The subscriptions of each connection.
    #[must_use]
    pub fn connections(&self) -> &[Vec<Subscription>] {
        &self.connections
    }

    /// The filters of the points that a connection does not subscribe to, because another
    /// filter or another connection takes care of them.
    #[must_use]
    pub fn other_filters(&self, connection: usize) -> Vec<String> {
        let own = self.connections.get(connection);
        self.filters
            .iter()
            .filter(|filter| own.is_none_or(|own| own.iter().all(|s| s.filter != **filter)))
            .cloned()
            .collect()
    }

    /// Index of the connection that receives the messages of a point with this filter.
    #[must_use]
    pub fn connection_for(&self, filter: &str) -> Option<usize> {
        self.connections.iter().position(|connection| {
            connection
                .iter()
                .any(|s| s.filter == filter || covers(&s.filter, filter))
        })
    }
}

/// Check if a topic matches a subscription filter (`+` and `#` wildcards).
///
/// The messages of a shared subscription (`$share/<group>/<filter>`) arrive with their own
/// topic, so only the part after the group is compared.
pub(super) fn topic_matches(filter: &str, topic: &str) -> bool {
    let filter = split_shared(filter).1;
    if starts_with_wildcard(filter) && topic.starts_with('$') {
        return false;
    }

    let mut filter_levels = filter.split('/');
    let mut topic_levels = topic.split('/');
    loop {
        match (filter_levels.next(), topic_levels.next()) {
            // Multi-level wildcard matches the parent level and everything below.
            (Some("#"), _) => return true,
            (Some("+"), Some(_)) => {}
            (Some(f), Some(t)) if f == t => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Split `$share/<group>/<filter>` into the group and the filter.
pub(crate) fn split_shared(filter: &str) -> (Option<&str>, &str) {
    match filter
        .strip_prefix("$share/")
        .and_then(|rest| rest.split_once('/'))
    {
        Some((group, filter)) => (Some(group), filter),
        None => (None, filter),
    }
}

/// Topics starting with `$` (such as `$SYS/...`) are not matched by a wildcard in the first
/// level, as required by the MQTT specification.
fn starts_with_wildcard(filter: &str) -> bool {
    filter.starts_with(['+', '#'])
}

/// Whether every message for `narrow` also comes for `wide`.
fn covers(wide: &str, narrow: &str) -> bool {
    // The broker gives a message of a shared subscription to one client of the group, so
    // another subscription cannot replace it, nor the other way round.
    if split_shared(wide).0.is_some() || split_shared(narrow).0.is_some() {
        return wide == narrow;
    }
    if starts_with_wildcard(wide) && narrow.starts_with('$') {
        return false;
    }

    let mut wide_levels = wide.split('/');
    let mut narrow_levels = narrow.split('/');
    loop {
        match (wide_levels.next(), narrow_levels.next()) {
            (Some("#"), _) => return true,
            (_, Some("#")) => return false,
            (Some("+"), Some(_)) => {}
            (Some(w), Some(n)) if w == n => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Whether some topic matches both filters.
fn overlaps(a: &str, b: &str) -> bool {
    let (a, b) = (split_shared(a).1, split_shared(b).1);
    if (starts_with_wildcard(a) && b.starts_with('$'))
        || (starts_with_wildcard(b) && a.starts_with('$'))
    {
        return false;
    }

    let mut a_levels = a.split('/');
    let mut b_levels = b.split('/');
    loop {
        match (a_levels.next(), b_levels.next()) {
            (Some("#"), _) | (_, Some("#")) => return true,
            (Some("+"), Some(_)) | (Some(_), Some("+")) => {}
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_other_filters() {
        let plan = SubscriptionPlan::new([("a/#", 1), ("a/+/t", 1), ("+/x", 1), ("b", 1)]);
        assert_eq!(plan.connections().len(), 2);
        assert_eq!(plan.other_filters(0), ["a/#", "a/+/t"]);
        assert_eq!(plan.other_filters(1), ["+/x", "a/+/t", "b"]);
        assert!(
            SubscriptionPlan::new([("a", 0), ("b", 0)])
                .other_filters(0)
                .is_empty()
        );
    }

    fn plan(filters: &[(&'static str, u8)]) -> Vec<Vec<(String, u8)>> {
        SubscriptionPlan::new(filters.iter().copied())
            .connections()
            .iter()
            .map(|connection| {
                connection
                    .iter()
                    .map(|s| (s.filter.clone(), s.qos))
                    .collect()
            })
            .collect()
    }

    fn sub(filter: &str, qos: u8) -> (String, u8) {
        (filter.to_string(), qos)
    }

    #[test]
    fn test_topic_matches_wildcards() {
        assert!(topic_matches("test/+/temp", "test/sensor1/temp"));
        assert!(topic_matches("test/#", "test/sensor1/temp"));
        assert!(topic_matches("test/#", "test"));
        assert!(!topic_matches("test/+", "test/a/b"));
        assert!(!topic_matches("test/+/temp", "test/temp"));
        assert!(!topic_matches("#", "$SYS/broker/uptime"));
        assert!(topic_matches("$SYS/#", "$SYS/broker/uptime"));
    }

    #[test]
    fn test_topic_matches_shared_subscription() {
        assert!(topic_matches("$share/group/sensors/#", "sensors/a/b"));
        assert!(topic_matches("$share/group/+/t", "a/t"));
        assert!(!topic_matches("$share/group/sensors/#", "other/a"));
        assert!(!topic_matches("$share/group/#", "$SYS/broker/uptime"));
    }

    #[test]
    fn test_covers() {
        for (wide, narrow) in [
            ("a/#", "a/+/t"),
            ("a/#", "a"),
            ("a/#", "a/#"),
            ("#", "a/b/#"),
            ("a/+/t", "a/b/t"),
            ("+/+", "+/b"),
            ("$SYS/#", "$SYS/broker/+"),
        ] {
            assert!(covers(wide, narrow), "{wide} covers {narrow}");
        }
        for (wide, narrow) in [
            ("a/+/t", "a/#"),
            ("a/+", "a/#"),
            ("a/b/t", "a/+/t"),
            ("a/+", "a"),
            ("a/+/c", "a/b/+"),
            ("#", "$SYS/broker/uptime"),
            ("a/#", "$share/g/a/b"),
            ("$share/g/a/#", "a/b"),
            ("$share/g/a/#", "$share/g/a/b"),
        ] {
            assert!(!covers(wide, narrow), "{wide} does not cover {narrow}");
        }
    }

    #[test]
    fn test_overlaps_agrees_with_matching() {
        // Every pair of filters is compared with what they match over all short topics.
        let levels = ["a", "b", "$x"];
        let mut topics: Vec<String> = Vec::new();
        for one in levels {
            topics.push(one.to_string());
            for two in levels {
                topics.push(format!("{one}/{two}"));
                for three in levels {
                    topics.push(format!("{one}/{two}/{three}"));
                }
            }
        }
        let parts = ["a", "b", "$x", "+", "#"];
        let mut filters: Vec<String> = Vec::new();
        for one in parts {
            filters.push(one.to_string());
            for two in parts {
                filters.push(format!("{one}/{two}"));
                for three in parts {
                    filters.push(format!("{one}/{two}/{three}"));
                }
            }
        }
        filters.retain(|filter| rumqttc::valid_filter(filter));

        for a in &filters {
            for b in &filters {
                let both = topics
                    .iter()
                    .any(|t| topic_matches(a, t) && topic_matches(b, t));
                assert_eq!(overlaps(a, b), both, "{a} and {b}");
                // `+` covers `a`, `b` and `$x` together only as far as the topics here go.
                if covers(a, b) {
                    assert!(
                        topics
                            .iter()
                            .all(|t| !topic_matches(b, t) || topic_matches(a, t)),
                        "{a} covers {b}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_plan_one_connection_without_overlap() {
        assert_eq!(
            plan(&[("b/#", 1), ("a/+", 0), ("a/+", 1), ("c", 2)]),
            [vec![sub("a/+", 1), sub("b/#", 1), sub("c", 2)]]
        );
        assert!(plan(&[]).is_empty());
    }

    #[test]
    fn test_plan_leaves_out_covered_filters() {
        // The remaining subscription delivers for both, so it takes the higher QoS.
        assert_eq!(plan(&[("a/#", 0), ("a/+/t", 2)]), [vec![sub("a/#", 2)]]);
    }

    #[test]
    fn test_plan_separates_partly_overlapping_filters() {
        let filters = [("a/+/c", 1), ("a/b/+", 1), ("x", 1)];
        assert_eq!(
            plan(&filters),
            [vec![sub("a/+/c", 1), sub("x", 1)], vec![sub("a/b/+", 1)]]
        );
        let plan = SubscriptionPlan::new(filters);
        assert_eq!(plan.connection_for("a/+/c"), Some(0));
        assert_eq!(plan.connection_for("a/b/+"), Some(1));
        assert_eq!(plan.connection_for("x"), Some(0));
        assert_eq!(plan.connection_for("unknown"), None);
    }

    #[test]
    fn test_plan_point_uses_the_connection_that_covers_it() {
        let plan = SubscriptionPlan::new([("a/#", 1), ("a/b/c", 1), ("+/b/c", 1)]);
        assert_eq!(plan.connections().len(), 2);
        let connection = plan.connection_for("a/b/c").expect("connection");
        assert!(
            plan.connections()[connection]
                .iter()
                .any(|s| covers(&s.filter, "a/b/c"))
        );
    }

    #[test]
    fn test_plan_keeps_shared_subscriptions_apart() {
        // The broker delivers for a shared subscription in addition to the others.
        assert_eq!(
            plan(&[("a/#", 1), ("$share/g/a/b", 1), ("$share/g/x", 1)]),
            [
                vec![sub("$share/g/a/b", 1), sub("$share/g/x", 1)],
                vec![sub("a/#", 1)]
            ]
        );
    }
}
