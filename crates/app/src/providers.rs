use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::Duration;

use rcgui_rc::RcState;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp(u64, u64);

type Reply = Result<Value, String>;

#[derive(Default)]
pub(crate) struct Providers {
    revision: AtomicU64,
    fetch: tokio::sync::Mutex<()>,
    cached: Mutex<Option<(Stamp, Reply)>>,
}

impl Providers {
    pub(crate) fn stamp(&self, rc: &RcState) -> Stamp {
        Stamp(rc.epoch(), self.revision.load(Ordering::SeqCst))
    }

    pub(crate) fn invalidate(&self) {
        let mut cached = self.cached.lock().unwrap();
        self.revision.fetch_add(1, Ordering::SeqCst);
        *cached = None;
    }

    fn current(&self, rc: &RcState, stamp: Stamp) -> bool {
        rc.is_live() && self.stamp(rc) == stamp
    }

    pub(crate) fn error(&self, rc: &RcState) -> Option<String> {
        let cached = self.cached.lock().unwrap();
        match cached.as_ref() {
            Some((stamp, Err(e))) if self.current(rc, *stamp) => Some(e.clone()),
            _ => None,
        }
    }

    fn record(&self, rc: &RcState, stamp: Stamp, reply: Reply) -> Value {
        let mut cached = self.cached.lock().unwrap();
        if !self.current(rc, stamp) {
            return json!({});
        }
        let value = reply.as_ref().cloned().unwrap_or_else(|_| json!({}));
        *cached = Some((stamp, reply));
        value
    }

    pub(crate) async fn get(&self, rc: &RcState) -> Value {
        let stamp = self.stamp(rc);
        let _fetch = self.fetch.lock().await;
        if !self.current(rc, stamp) {
            return json!({});
        }
        if let Some((key, Ok(value))) = self.cached.lock().unwrap().as_ref() {
            if *key == stamp {
                return value.clone();
            }
        }
        let client = rc.client().await;
        if !self.current(rc, stamp) {
            return json!({});
        }
        let reply = tokio::time::timeout(Duration::from_secs(8), client.config_providers()).await;
        let result = match reply {
            Ok(Ok(value)) if value["providers"].as_array().is_some_and(|a| !a.is_empty()) => {
                Ok(value)
            }
            Ok(Ok(_)) => Err(rcgui_i18n::t("rclone 未返回后端类型列表").to_string()),
            Ok(Err(e)) => Err(e.describe()),
            Err(_) => Err(rcgui_i18n::t("请求超时").to_string()),
        };
        self.record(rc, stamp, result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use rcgui_rc::RcClient;

    #[tokio::test]
    async fn an_old_reply_or_error_cannot_replace_the_current_registry() {
        let rc = RcState::new();
        let cache = Providers::default();
        let client = Arc::new(RcClient::new("http://127.0.0.1:1", None, None));
        rc.set_connected(client.clone()).await;
        let old = cache.stamp(&rc);
        // Even reconnecting at the same URL may reach a different binary.
        rc.set_connected(client).await;
        let current = cache.stamp(&rc);
        let expected = json!({"providers": [{"Name": "webdav"}]});
        assert_eq!(cache.record(&rc, current, Ok(expected.clone())), expected);
        assert_eq!(
            cache.record(&rc, old, Ok(json!({"providers": [{"Name": "s3"}]}))),
            json!({})
        );
        assert_eq!(
            cache.record(&rc, old, Err("late failure".into())),
            json!({})
        );
        assert_eq!(cache.get(&rc).await, expected);
        assert_eq!(cache.error(&rc), None);
        cache.invalidate();
        assert_eq!(cache.record(&rc, current, Ok(expected)), json!({}));
        rc.set_disconnected(None).await;
        assert_eq!(cache.get(&rc).await, json!({}));
    }
}
