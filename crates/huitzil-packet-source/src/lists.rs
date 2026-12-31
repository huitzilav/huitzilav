// SPDX-License-Identifier: MPL-2.0
//! PKS-D36. A film from a list over our own network. Only for Rust.
use crate::{api::Source, link::Network, types::*};
use huitzil::ListDownload;
use huitzil_transport_http::{HttpErrorKind, SharedReader, TransportStats};
use std::sync::Arc;

/// Returns one reference for use with [crate::api], and what the requests did. Loading begins at once.
///
/// The reader only lends its address, headers, login, retries, buffer and outage switch. Don't open it.
/// New headers count from the next request on. The film ends its requests itself when it is cancelled
/// or released, so the reader needn't be closed.
///
/// `allowed` is asked for each address before a request, the first one included. A refused one ends
/// the film with [UNSUPPORTED]. A redirect isn't asked about, and the login stays away from other
/// servers (HTTP-D50). But the segments of a list that was redirected lie beside its new address
/// unless it names them in full, so `allowed` has to know that one too.
///
/// In [State] `net_error` is an HTTP status, or one of `HUITZIL_HTTP_*` as a negative number.
/// [SEPARATE_AUDIO] isn't needed: sound with a list of its own always works.
pub fn list_source(
    reader: Arc<SharedReader>,
    config: Config,
    allowed: impl Fn(&str) -> bool + Send + Sync + 'static,
) -> Result<(Ptr, ListMonitor), i32> {
    let lists = Arc::new(ListDownload::new(reader, allowed));
    let source = Source::spawn(Network::Own(lists.clone()), config)?;
    Ok((Arc::into_raw(source).cast_mut().cast(), ListMonitor(lists)))
}

/// The requests of one film, from any thread. It may outlive the film.
#[derive(Clone)]
pub struct ListMonitor(Arc<ListDownload>);
impl ListMonitor {
    /// The sum over the lists and segments so far.
    pub fn stats(&self) -> TransportStats {
        self.0.stats()
    }
    /// Why the latest request failed. `None` again after one that worked.
    pub fn last_error(&self) -> Option<HttpErrorKind> {
        self.0.last_error()
    }
}
