//! Mail, served over the ADE socket.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use colony_exec::ade::Extension;
use colony_mail::{Keychain, Mail, Store};
use serde_json::Value;

struct Served(Mail);

impl Extension for Served {
    fn prefix(&self) -> &'static str {
        "mail_"
    }

    fn handle<'a>(
        &'a self,
        method: &'a str,
        params: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(self.0.handle(method, params))
    }
}

/// Starts the mail engine on this person's own copy.
pub fn start() -> colony_mail::Result<Arc<dyn Extension>> {
    let store = Store::open(&Store::default_root())?;
    Ok(Arc::new(Served(Mail::start(store, Keychain)?)))
}
