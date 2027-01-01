use core::fmt::Debug;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::Version;

/// Ties an action name to its request and response payloads, so a call and its answer cannot be
/// mismatched at compile time.
pub trait Action: Send + Sync + 'static {
    const NAME: &'static str;
    const VERSION: Version;
    type Request: Serialize + DeserializeOwned + Debug + Clone + Send + Sync + 'static;
    type Response: Serialize + DeserializeOwned + Debug + Clone + Send + Sync + 'static;
}

/// The `{}` payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

macro_rules! actions {
    ($version:expr; $($name:ident: $request:ty => $response:ty;)+) => {$(
        #[derive(Debug, Clone, Copy)]
        pub struct $name;

        impl $crate::Action for $name {
            const NAME: &'static str = stringify!($name);
            const VERSION: $crate::Version = $version;
            type Request = $request;
            type Response = $response;
        }
    )+};
}

pub(crate) use actions;
