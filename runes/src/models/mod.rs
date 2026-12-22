//! What runes knows about the model in use: its limits and how it thinks. Comes from the
//! [cache](cache) when fresh enough, else from the provider's models API.

mod anthropic;
pub mod cache;
mod gemini;
mod openai;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub use runes_protocol::provider::{Info, Thinking, ThinkingLevel};

/// Thinking levels offered for a model given what its models API reported.
pub fn supported_levels(info: &Info) -> Vec<ThinkingLevel> {
    if info.thinking == Some(Thinking::None) {
        return vec![ThinkingLevel::Default];
    }
    if let Some(levels) = &info.thinking_levels {
        let mut out = vec![ThinkingLevel::Default];
        for level in ThinkingLevel::ALL {
            if level != ThinkingLevel::Default && levels.contains(&level) {
                out.push(level);
            }
        }
        return out;
    }
    ThinkingLevel::STANDARD.to_vec()
}
use tokio::sync::OnceCell;

use crate::config::Kind;
use cache::{Plan, Slot};

type Fetch = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Info, ()>> + Send>> + Send + Sync>;

/// The model's `Info`, looked up once, on first use, and shared by every clone.
#[derive(Clone)]
pub struct Known(Arc<Inner>);

struct Inner {
    info: OnceCell<Info>,
    fetch: Fetch,
    cache: Option<Slot>,
}

impl Known {
    /// Ask `kind`'s models API about `model`, through the cache in `cache` if given.
    pub fn lookup(
        kind: Kind,
        base_url: &str,
        api_key: &str,
        model: &str,
        cache: Option<Slot>,
    ) -> Self {
        let (url, key, model) = (base_url.to_string(), api_key.to_string(), model.to_string());
        let fetch: Fetch = Arc::new(move || {
            let (url, key, model) = (url.clone(), key.clone(), model.clone());
            Box::pin(async move {
                match kind {
                    Kind::OpenAi => openai::lookup(&url, &key, &model).await,
                    Kind::Anthropic => anthropic::lookup(&url, &key, &model).await,
                    Kind::Gemini => gemini::lookup(&url, &key, &model).await,
                    Kind::Extension => Err(()), // Bound to the host after startup.
                }
            })
        });
        Self::new(fetch, cache)
    }

    /// A live handshake supersedes the cache, even when the entry is fresh.
    pub fn registered(host: Arc<crate::ext::Host>, slot: Slot) -> Self {
        let fetch: Fetch = Arc::new(move || {
            let (host, slot) = (host.clone(), slot.clone());
            Box::pin(async move {
                let (provider, model) = slot.key.split_once('/').ok_or(())?;
                let registration = host.registration(provider).await;
                let catalog = registration.and_then(|r| r.models.as_deref());
                let info = catalog.and_then(|list| list.iter().find(|m| m.id == model));
                let _ = cache::replace_catalog(
                    &slot.path,
                    provider,
                    catalog.unwrap_or_default(),
                    now(),
                );
                Ok(info.map(|m| m.info.clone()).unwrap_or_default())
            })
        });
        Self::new(fetch, None)
    }

    fn new(fetch: Fetch, cache: Option<Slot>) -> Self {
        Self(Arc::new(Inner {
            info: OnceCell::new(),
            fetch,
            cache,
        }))
    }

    /// The model's `Info`. The first call may wait on the models API; later ones don't.
    /// Empty when nothing is known.
    pub async fn get(&self) -> Info {
        self.0.info.get_or_init(|| self.load()).await.clone()
    }

    /// Drop the model's cache entry, so the next run asks the models API again. For a
    /// request the provider rejected over the limits or thinking settings.
    pub fn forget(&self) {
        if let Some(slot) = &self.0.cache {
            let _ = cache::remove(slot);
        }
    }

    async fn load(&self) -> Info {
        let Inner { fetch, cache, .. } = &*self.0;
        let now = now();
        if let Some(slot) = cache {
            match cache::plan(cache::get(slot).filter(|entry| entry.source == "api"), now) {
                Plan::Use(info) => return info,
                Plan::UseAndRefresh(info) => {
                    let (fetch, slot) = (fetch.clone(), slot.clone());
                    tokio::spawn(async move {
                        if let Ok(fresh) = fetch().await {
                            let _ = cache::put(&slot, &fresh, now);
                        }
                    });
                    return info;
                }
                Plan::Fetch => {}
            }
        }
        match fetch().await {
            Ok(info) => {
                if let Some(slot) = cache {
                    // Only a cache: a failed write costs one more lookup next run.
                    let _ = cache::put(slot, &info, now);
                }
                info
            }
            // Not cached, so the next run asks again.
            Err(()) => Info::default(),
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    fn info(n: u64) -> Info {
        Info {
            context_tokens: Some(n),
            ..Info::default()
        }
    }

    /// A fetch that answers `answer` and counts its calls.
    fn counting(answer: Result<Info, ()>) -> (Fetch, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let fetch: Fetch = Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
            let answer = answer.clone();
            Box::pin(async move { answer })
        });
        (fetch, calls)
    }

    fn slot(name: &str) -> Slot {
        let dir = std::env::temp_dir().join(format!("runes-known-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Slot {
            path: dir.join("models.json"),
            key: "openai/m".into(),
        }
    }

    #[tokio::test]
    async fn a_fresh_entry_means_no_lookup() {
        let s = slot("fresh");
        cache::put(&s, &info(100), now()).unwrap();
        let (fetch, calls) = counting(Ok(info(999)));
        let known = Known::new(fetch, Some(s));
        assert_eq!(known.get().await, info(100));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_missing_entry_is_looked_up_once_and_saved() {
        let s = slot("missing");
        let (fetch, calls) = counting(Ok(info(200)));
        let known = Known::new(fetch, Some(s.clone()));
        let other = known.clone();
        let (a, b) = tokio::join!(known.get(), other.get());
        assert_eq!((a, b), (info(200), info(200)));
        assert_eq!(known.get().await, info(200));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "shared by clones and calls"
        );
        assert_eq!(cache::get(&s).unwrap().info, info(200));
    }

    #[tokio::test]
    async fn an_old_entry_is_used_now_and_refreshed_for_next_time() {
        let s = slot("stale");
        cache::put(&s, &info(1), now() - cache::FRESH_SECS - 1).unwrap();
        let (fetch, _) = counting(Ok(info(2)));
        assert_eq!(Known::new(fetch, Some(s.clone())).get().await, info(1));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while cache::get(&s).unwrap().info != info(2) {
            assert!(std::time::Instant::now() < deadline, "never refreshed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn forget_drops_only_this_models_entry() {
        let s = slot("forget");
        let other = Slot {
            key: "openai/other".into(),
            ..s.clone()
        };
        cache::put(&s, &info(1), now()).unwrap();
        cache::put(&other, &info(2), now()).unwrap();
        let (fetch, _) = counting(Ok(info(3)));
        Known::new(fetch, Some(s.clone())).forget();
        assert_eq!(cache::get(&s), None);
        assert_eq!(cache::get(&other).unwrap().info, info(2));
    }

    #[tokio::test]
    async fn a_failed_lookup_knows_nothing_and_saves_nothing() {
        let s = slot("failed");
        let (fetch, _) = counting(Err(()));
        assert_eq!(
            Known::new(fetch, Some(s.clone())).get().await,
            Info::default()
        );
        assert_eq!(cache::get(&s), None);
    }
}
