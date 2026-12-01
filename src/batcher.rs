//! Groups the messages a customer sends in a row and makes sure each customer's
//! messages are processed one batch at a time (never in parallel).
//!
//! Flow: the first message for a customer starts a worker. The worker waits until the
//! customer has been quiet for a moment, takes everything pending, replies once, and
//! repeats until nothing is left. Messages arriving while it works go to the next batch.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use uuid::Uuid;

/// (business_id, customer phone)
pub type Key = (Uuid, String);

#[derive(Default)]
pub struct Batcher {
    inner: Mutex<HashMap<Key, Pending>>,
}

struct Pending {
    /// Each message; None = non-text (audio, image...).
    items: Vec<Option<String>>,
    first_at: Instant,
    last_at: Instant,
    business_number: String,
}

pub struct Batch {
    pub texts: Vec<String>,
    pub had_non_text: bool,
    pub business_number: String,
    /// When the first message of this batch arrived.
    pub first_at: Instant,
}

impl Batcher {
    /// A panic elsewhere must not leave the map unusable for every customer.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Pending>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues a message. Returns true when no worker is running for this customer,
    /// meaning the caller must start one.
    pub fn push(&self, key: Key, business_number: &str, item: Option<String>) -> bool {
        let now = Instant::now();
        let mut map = self.lock();
        match map.get_mut(&key) {
            Some(p) => {
                if p.items.is_empty() {
                    p.first_at = now;
                }
                p.items.push(item);
                p.last_at = now;
                p.business_number = business_number.to_string();
                false
            }
            None => {
                map.insert(
                    key,
                    Pending {
                        items: vec![item],
                        first_at: now,
                        last_at: now,
                        business_number: business_number.to_string(),
                    },
                );
                true
            }
        }
    }

    /// How long until the customer has been quiet for `quiet`. None = ready now.
    pub fn wait_left(&self, key: &Key, quiet: Duration) -> Option<Duration> {
        let map = self.lock();
        let since = map.get(key)?.last_at.elapsed();
        (since < quiet).then(|| quiet - since)
    }

    /// Takes everything pending for this customer. None = nothing left: the entry is
    /// removed and the worker must stop (the next message will start a new one).
    pub fn take(&self, key: &Key) -> Option<Batch> {
        let mut map = self.lock();
        let p = map.get_mut(key)?;
        if p.items.is_empty() {
            map.remove(key);
            return None;
        }
        let items = std::mem::take(&mut p.items);
        let had_non_text = items.iter().any(Option::is_none);
        Some(Batch {
            texts: items.into_iter().flatten().collect(),
            had_non_text,
            business_number: p.business_number.clone(),
            first_at: p.first_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(phone: &str) -> Key {
        (Uuid::nil(), phone.to_string())
    }

    #[test]
    fn batches_messages_per_customer() {
        let b = Batcher::default();
        assert!(b.push(key("1"), "57323", Some("hola".into())), "first message starts a worker");
        assert!(!b.push(key("1"), "57323", Some("hola".into())), "worker already running");
        assert!(!b.push(key("1"), "57323", None));
        assert!(b.push(key("2"), "57323", Some("otro cliente".into())), "other customer, own worker");

        let batch = b.take(&key("1")).unwrap();
        assert_eq!(batch.texts, ["hola", "hola"]);
        assert!(batch.had_non_text);

        // A message arriving while the worker processes goes to the next batch,
        // without starting a second worker.
        assert!(!b.push(key("1"), "57323", Some("Holaa".into())));
        assert_eq!(b.take(&key("1")).unwrap().texts, ["Holaa"]);

        // Nothing left: the worker stops and the next message starts a new one.
        assert!(b.take(&key("1")).is_none());
        assert!(b.push(key("1"), "57323", Some("de nuevo".into())));
    }

    #[test]
    fn waits_until_quiet() {
        let b = Batcher::default();
        b.push(key("1"), "57323", Some("hola".into()));
        assert!(b.wait_left(&key("1"), Duration::from_secs(60)).is_some());
        assert!(b.wait_left(&key("1"), Duration::ZERO).is_none());
    }
}
