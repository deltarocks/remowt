use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use zbus::zvariant::{OwnedValue, Type};

#[derive(Serialize, Deserialize, Type, PartialEq, Debug)]
pub struct Identity {
    pub kind: String,
    pub details: HashMap<String, OwnedValue>,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind.clone(),
            details: self
                .details
                .iter()
                .map(|(k, v)| (k.clone(), v.try_clone().expect("no fds are expected")))
                .collect(),
        }
    }
}

#[derive(Serialize, Deserialize, Type, PartialEq, Debug)]
pub struct BackendRequest {
    pub cookie: String,
    pub environment: HashMap<String, String>,
    pub prompter_path: String,
    pub identity: Identity,
}
