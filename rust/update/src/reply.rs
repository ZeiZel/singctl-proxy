//! JSON reply shapes shared with the `singctl update` CLI contract.

use serde::{Deserialize, Serialize};

use crate::github::Offer;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckReply {
    pub status: String,
    pub version: String,
    pub current: String,
    pub size: u64,
    pub notes: String,
    pub url: String,
    pub token: String,
    pub message: String,
}

impl CheckReply {
    pub fn available(offer: &Offer) -> Self {
        Self {
            status: "available".to_string(),
            version: offer.version.clone(),
            current: offer.current.clone(),
            size: offer.size,
            notes: offer.notes.clone(),
            url: offer.url.clone(),
            token: offer.token.clone(),
            message: format!(
                "singctl {} is available ({} bytes); confirm to download and install",
                offer.version, offer.size
            ),
        }
    }

    pub fn current(current: &str, message: impl Into<String>) -> Self {
        Self {
            status: "current".to_string(),
            version: current.to_string(),
            current: current.to_string(),
            size: 0,
            notes: String::new(),
            url: String::new(),
            token: String::new(),
            message: message.into(),
        }
    }

    pub fn deferred(
        current: &str,
        offer: Option<&Offer>,
        version_hint: &str,
        message: impl Into<String>,
    ) -> Self {
        let mut reply = Self::error(current, message);
        reply.status = "deferred".to_string();
        if let Some(offer) = offer {
            reply.version = offer.version.clone();
            reply.size = offer.size;
            reply.notes = offer.notes.clone();
            reply.url = offer.url.clone();
            reply.token = offer.token.clone();
        } else if !version_hint.is_empty() {
            reply.version = version_hint.to_string();
        }
        reply
    }

    pub fn error(current: &str, message: impl Into<String>) -> Self {
        Self {
            status: "error".to_string(),
            version: String::new(),
            current: current.to_string(),
            size: 0,
            notes: String::new(),
            url: String::new(),
            token: String::new(),
            message: message.into(),
        }
    }

    pub fn error_with_offer(
        current: &str,
        offer: Option<&Offer>,
        message: impl Into<String>,
    ) -> Self {
        let mut reply = Self::error(current, message);
        if let Some(offer) = offer {
            reply.version = offer.version.clone();
            reply.size = offer.size;
            reply.notes = offer.notes.clone();
            reply.url = offer.url.clone();
            reply.token = offer.token.clone();
        }
        reply
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionResult {
    pub status: String,
    pub message: String,
}

impl ActionResult {
    pub fn installed(message: impl Into<String>) -> Self {
        Self {
            status: "installed".to_string(),
            message: message.into(),
        }
    }

    pub fn deferred(message: impl Into<String>) -> Self {
        Self {
            status: "deferred".to_string(),
            message: message.into(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            status: "error".to_string(),
            message: message.into(),
        }
    }
}
