use bifrostlink::error::{ErrorT, ListenerForYourRequestHasBeenDeadError, ResponseError};
use bifrostlink::AddressT;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Hash, Eq, Debug, PartialEq, Deserialize)]
pub enum Address {
	User,
    Agent,
}
impl AddressT for Address {}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("listener is dead")]
    ListenerDead,
    #[error("response: {0}")]
    Response(String),
}
impl From<ListenerForYourRequestHasBeenDeadError> for Error {
    fn from(_value: ListenerForYourRequestHasBeenDeadError) -> Self {
        Self::ListenerDead
    }
}
impl From<serde_json::Error> for Error {
    fn from(_value: serde_json::Error) -> Self {
        Self::ListenerDead
    }
}
impl From<Error> for ResponseError {
    fn from(val: Error) -> Self {
        ResponseError(val.to_string())
    }
}
impl From<ResponseError> for Error {
    fn from(value: ResponseError) -> Self {
        Self::Response(value.0)
    }
}
impl ErrorT for Error {}
