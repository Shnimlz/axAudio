// Each caller owns its deadline. If the initializer is cancelled Tokio hands
// initialization to a waiting caller. Dropping the last caller cancels all work.
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::OnceCell;

type Slot<T> = Arc<OnceCell<Result<T, String>>>;
pub(super) struct Flights<K, T> {
    slots: Mutex<HashMap<K, (Slot<T>, usize)>>,
}
impl<K, T> Default for Flights<K, T> {
    fn default() -> Self {
        Self {
            slots: Mutex::default(),
        }
    }
}
struct Subscription<'a, K: Eq + Hash, T> {
    flights: &'a Flights<K, T>,
    key: K,
}
impl<K: Eq + Hash, T> Drop for Subscription<'_, K, T> {
    fn drop(&mut self) {
        let mut slots = self.flights.slots.lock().unwrap();
        let (_, users) = slots.get_mut(&self.key).unwrap();
        *users -= 1;
        if *users == 0 {
            slots.remove(&self.key);
        }
    }
}

#[derive(Default)]
pub(super) struct Metrics {
    pub joined: AtomicUsize,
    pub timeouts: AtomicUsize,
    pub hits: AtomicUsize,
    pub evictions: AtomicUsize,
}

impl<K: Eq + Hash + Clone, T: Clone> Flights<K, T> {
    pub async fn run(
        &self,
        key: Option<K>,
        limit: Duration,
        metrics: &Metrics,
        work: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let result = tokio::time::timeout(limit, async {
            let Some(key) = key else {
                return work.await;
            };
            let cell = {
                let mut slots = self.slots.lock().unwrap();
                let (cell, users) = slots.entry(key.clone()).or_default();
                if *users != 0 {
                    metrics.joined.fetch_add(1, Ordering::Relaxed);
                }
                *users += 1;
                cell.clone()
            };
            let _subscription = Subscription { flights: self, key };
            cell.get_or_init(|| work).await.clone()
        })
        .await;
        result.unwrap_or_else(|_| {
            metrics.timeouts.fetch_add(1, Ordering::Relaxed);
            Err(format!(
                "Tiempo de resolución agotado ({} ms)",
                limit.as_millis()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const LIMIT: Duration = Duration::from_secs(2);

    #[tokio::test]
    async fn cancelled_initializer_hands_off_to_waiter() {
        let flights = Flights::default();
        let stats = Metrics::default();
        let mut first = Box::pin(flights.run(Some("song"), LIMIT, &stats, std::future::pending()));
        let mut second = Box::pin(flights.run(Some("song"), LIMIT, &stats, async { Ok(17) }));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        drop(first);
        assert_eq!(second.await, Ok(17));
        assert!(flights.slots.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn timeout_releases_key_and_drops_work() {
        let flights = Flights::default();
        let stats = Metrics::default();
        let result = flights
            .run(
                Some(1),
                Duration::from_millis(5),
                &stats,
                std::future::pending(),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(stats.timeouts.load(Ordering::Relaxed), 1);
        assert!(flights.slots.lock().unwrap().is_empty());
        assert_eq!(
            flights.run(Some(1), LIMIT, &stats, async { Ok(42) }).await,
            Ok(42)
        );
    }

    #[tokio::test]
    async fn errors_are_shared_only_while_in_flight() {
        let flights = Flights::default();
        let stats = Metrics::default();
        let (first, second) = tokio::join!(biased;
            flights.run(Some(1),LIMIT,&stats,async{tokio::task::yield_now().await;Err("failed".into())}),
            flights.run(Some(1),LIMIT,&stats,async{Ok(42)})
        );
        assert_eq!(first, Err("failed".into()));
        assert_eq!(first, second);
        assert_eq!(
            flights.run(Some(1), LIMIT, &stats, async { Ok(42) }).await,
            Ok(42)
        );
    }
}
