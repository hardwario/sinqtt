//! Subscriptions that a persistent session still has from an earlier configuration.

use super::topics::{Subscription, topic_matches};
use rumqttc::Publish;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Topics with more levels or a greater length have too many filters to remove them all.
const MAX_LEVELS: usize = 8;
const MAX_TOPIC_LENGTH: usize = 256;
/// Limits the memory for topics that were dealt with.
const MAX_TOPICS: usize = 10_000;
/// After this many requests during which the connection ended, the broker probably does not
/// accept them.
const MAX_FAILURES: u8 = 2;
/// How long messages for a removed subscription can still arrive from the broker's queue.
const DRAIN_TIME: Duration = Duration::from_secs(60);

/// Finds the subscriptions that a session has besides those of the configuration.
///
/// The broker does not list them, but messages hint at them: one that no current filter
/// matches, or two equal ones in a row, which can be the copies for two subscriptions. All
/// filters that match the topic are then removed, except the current ones. If the hint was
/// wrong, because a device sent the same value twice, this does no harm.
#[derive(Debug, Default)]
pub(super) struct Leftovers {
    hasher: RandomState,
    last_message: Option<u64>,
    /// The topics whose filters were removed, and when.
    topics: HashMap<String, Instant>,
    /// The broker has not confirmed the last request to remove subscriptions.
    requested: bool,
    failures: u8,
    warned: bool,
}

impl Leftovers {
    /// The filters to remove because of this message. Usually there are none.
    pub fn filters_to_remove(
        &mut self,
        message: &Publish,
        subscriptions: &[Subscription],
        now: Instant,
    ) -> Vec<String> {
        let topic = message.topic.as_str();
        let hash = self.hasher.hash_one((topic, message.payload.as_ref()));
        let repeated = self.last_message.replace(hash) == Some(hash);
        let unused = !subscriptions
            .iter()
            .any(|subscription| topic_matches(&subscription.filter, topic));
        if !repeated && !unused {
            return Vec::new();
        }

        if let Some(removed) = self.topics.get(topic) {
            if unused && now.duration_since(*removed) > DRAIN_TIME {
                self.warn(topic);
            }
            return Vec::new();
        }
        if topic.len() > MAX_TOPIC_LENGTH || topic.split('/').count() > MAX_LEVELS {
            if unused {
                self.warn(topic);
            }
            return Vec::new();
        }
        // With one request at a time, it is clear which one a broker does not accept.
        if self.requested || self.topics.len() >= MAX_TOPICS {
            return Vec::new();
        }

        if unused && self.topics.is_empty() {
            info!(
                "Ignoring messages on topic {topic}, which no point uses. Removing the subscriptions that the broker has kept from an earlier configuration"
            );
        } else {
            debug!("Removing other subscriptions that match topic {topic}");
        }
        self.topics.insert(topic.to_string(), now);
        self.requested = true;
        let mut filters = filters_matching(topic);
        filters.retain(|filter| subscriptions.iter().all(|s| s.filter != *filter));
        filters
    }

    /// A request to remove subscriptions was made.
    pub const fn requested(&mut self) {
        self.requested = true;
    }

    /// The broker has confirmed the request.
    pub const fn confirmed(&mut self) {
        self.requested = false;
    }

    /// There is a new connection. Returns whether it makes sense to go on: a broker that
    /// does not accept a request ends the connection, and would do so each time.
    pub fn reconnected(&mut self) -> bool {
        if std::mem::take(&mut self.requested) {
            self.failures += 1;
            self.topics.clear();
        }
        self.failures < MAX_FAILURES
    }

    fn warn(&mut self, topic: &str) {
        if !std::mem::replace(&mut self.warned, true) {
            warn!(
                "The broker keeps sending messages on topic {topic}, which no point uses, because of an earlier configuration. Use a new client_id, or remove the session in the broker"
            );
        }
    }
}

/// All filters that match a topic, except those of shared subscriptions.
fn filters_matching(topic: &str) -> Vec<String> {
    let mut filters = vec!["#".to_string()];
    let mut beginnings = vec![String::new()];
    for (i, level) in topic.split('/').enumerate() {
        beginnings = beginnings
            .iter()
            .flat_map(|beginning| {
                [level, "+"].map(|level| {
                    if i == 0 {
                        level.to_string()
                    } else {
                        format!("{beginning}/{level}")
                    }
                })
            })
            .collect();
        filters.extend(beginnings.iter().map(|beginning| format!("{beginning}/#")));
    }
    filters.extend(beginnings);
    // A wildcard does not match the first level of topics such as `$SYS/...`.
    filters.retain(|filter| topic_matches(filter, topic));
    filters
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumqttc::QoS;

    fn subscriptions(filters: &[&str]) -> Vec<Subscription> {
        filters
            .iter()
            .map(|filter| Subscription {
                filter: filter.to_string(),
                qos: 1,
            })
            .collect()
    }

    fn message(topic: &str, payload: &str) -> Publish {
        Publish::new(topic, QoS::AtLeastOnce, payload)
    }

    fn sorted(mut filters: Vec<String>) -> Vec<String> {
        filters.sort();
        filters
    }

    #[test]
    fn test_filters_matching() {
        assert_eq!(
            sorted(filters_matching("a/b")),
            [
                "#", "+/#", "+/+", "+/+/#", "+/b", "+/b/#", "a/#", "a/+", "a/+/#", "a/b", "a/b/#"
            ]
        );
        assert_eq!(
            sorted(filters_matching("$SYS/x")),
            ["$SYS/#", "$SYS/+", "$SYS/+/#", "$SYS/x", "$SYS/x/#"]
        );
        assert!(filters_matching("/a").contains(&"/+".to_string()));
        assert_eq!(filters_matching("1/2/3/4/5/6/7/8").len(), 767);
    }

    #[test]
    fn test_unused_topic_removes_all_filters_but_the_current_ones() {
        let mut leftovers = Leftovers::default();
        let own = subscriptions(&["b/#", "a/+/c"]);
        let now = Instant::now();
        assert!(
            leftovers
                .filters_to_remove(&message("b/x", "1"), &own, now)
                .is_empty()
        );
        let filters = leftovers.filters_to_remove(&message("a/x", "1"), &own, now);
        assert_eq!(sorted(filters), sorted(filters_matching("a/x")));
    }

    #[test]
    fn test_equal_messages_in_a_row_remove_other_filters_once() {
        let mut leftovers = Leftovers::default();
        let own = subscriptions(&["a/#"]);
        let now = Instant::now();
        let mut check = |topic, payload| {
            let filters = leftovers.filters_to_remove(&message(topic, payload), &own, now);
            leftovers.confirmed();
            filters
        };
        assert!(check("a/t", "1").is_empty());
        assert!(check("a/t", "2").is_empty());
        assert!(check("a/u", "2").is_empty());
        assert!(check("a/t", "2").is_empty());
        let filters = check("a/t", "2");
        assert!(filters.contains(&"a/t".to_string()));
        assert!(!filters.contains(&"a/#".to_string()));
        assert!(check("a/t", "2").is_empty());
    }

    #[test]
    fn test_one_request_at_a_time() {
        let mut leftovers = Leftovers::default();
        let now = Instant::now();
        let mut removes = |topic| {
            !leftovers
                .filters_to_remove(&message(topic, "1"), &[], now)
                .is_empty()
        };
        assert!(removes("a"));
        assert!(!removes("b"));
        leftovers.confirmed();
        assert!(
            !leftovers
                .filters_to_remove(&message("b", "2"), &[], now)
                .is_empty()
        );
    }

    #[test]
    fn test_gives_up_if_the_connection_ends_each_time() {
        let mut leftovers = Leftovers::default();
        let now = Instant::now();
        assert!(leftovers.reconnected());
        for goes_on in [true, false] {
            let filters = leftovers.filters_to_remove(&message("a", "1"), &[], now);
            assert!(!filters.is_empty());
            assert_eq!(leftovers.reconnected(), goes_on);
        }
    }

    #[test]
    fn test_warns_if_messages_keep_coming() {
        let mut leftovers = Leftovers::default();
        let now = Instant::now();
        leftovers.filters_to_remove(&message("a", "1"), &[], now);
        leftovers.filters_to_remove(&message("a", "2"), &[], now + DRAIN_TIME);
        assert!(!leftovers.warned);
        let later = now + DRAIN_TIME + Duration::from_secs(1);
        leftovers.filters_to_remove(&message("a", "3"), &[], later);
        assert!(leftovers.warned);
    }

    #[test]
    fn test_topic_with_too_many_filters() {
        for topic in ["1/2/3/4/5/6/7/8/9".to_string(), "x".repeat(257)] {
            let mut leftovers = Leftovers::default();
            let filters = leftovers.filters_to_remove(&message(&topic, "1"), &[], Instant::now());
            assert!(filters.is_empty());
            assert!(leftovers.warned);
        }
    }
}
