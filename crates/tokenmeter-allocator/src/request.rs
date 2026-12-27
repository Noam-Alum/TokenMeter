/// Identifies a request. Ids are handed out in order of arrival, so a lower
/// id is an older request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(pub u64);

/// One request as the allocator sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request<'a> {
    /// Identity and arrival order.
    pub id: RequestId,
    /// The user's identity, matched against the policy's member names.
    pub user: &'a str,
    /// Sequences the engine generates for it: 1 unless the request asks for
    /// several answers. Each needs its own position.
    pub sequences: u32,
    /// Whether it has been forwarded to the engine.
    pub started: bool,
    /// Whether it shortens a conversation (see `compact_stems`).
    pub compact: bool,
}
