use bytes::Bytes;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

// ============================================================================
// Sensitive Header Handling
// ============================================================================

/// Headers whose values must never leave the process — neither stored in the
/// request log nor interpolated into a mock response by templating.
///
/// Defined here (rather than in one consumer) so `handler.rs` and
/// `template.rs` can't drift apart on what counts as a secret.
pub const SENSITIVE_HEADERS: &[&str] = &["authorization", "cookie", "set-cookie"];

/// True if `name` names a header carrying credentials. Case-insensitive, so
/// it works on both already-normalized and raw header names.
pub fn is_sensitive_header(name: &str) -> bool {
    SENSITIVE_HEADERS
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
}

// ============================================================================
// Query Parameter Matching Types
// ============================================================================

/// Matcher for URL query parameters
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct QueryParamMatcher {
    /// Parameters that must match
    #[serde(default)]
    pub params: HashMap<String, QueryParamValue>,

    /// Case-sensitive parameter names that must be absent, even with empty values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden: Vec<String>,

    /// If true, request must not have extra params beyond those specified
    #[serde(default)]
    pub strict: bool,
}

/// Value matcher for a single query parameter
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum QueryParamValue {
    /// Exact value match (simple string)
    Exact(String),

    /// Pattern-based matching
    Pattern(QueryParamPattern),
}

/// Pattern matching options for query parameters
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum QueryParamPattern {
    /// Regex pattern match
    Regex(String),
    /// Any value (parameter must exist)
    Any,
    /// One of the values a *repeated* query parameter carried — matches if
    /// any occurrence of the key equals this value. For a key sent once,
    /// behaves exactly like [`QueryParamValue::Exact`].
    Contains(String),
    /// The exact, ordered set of values a repeated query parameter carried —
    /// `?tag=a&tag=b` matches only `["a", "b"]`, not `["b", "a"]` or `["a"]`.
    List(Vec<String>),
}

// ============================================================================
// Header Matching Types
// ============================================================================

/// Matcher for HTTP headers
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HeaderMatcher {
    /// Headers that must be present and match
    #[serde(default)]
    pub required: HashMap<String, HeaderValue>,

    /// Headers that must NOT be present
    #[serde(default)]
    pub forbidden: Vec<String>,

    /// If true, request must not have extra headers beyond required
    #[serde(default)]
    pub strict: bool,
}

/// Value matcher for a single header
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum HeaderValue {
    /// Exact value match (simple string)
    Exact(String),

    /// Pattern-based matching
    Pattern(HeaderPattern),
}

/// Pattern matching options for headers
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum HeaderPattern {
    /// Regex pattern match
    Regex(String),
    /// Any value (header must exist)
    Any,
    /// Starts with prefix
    Prefix(String),
    /// Contains substring
    Contains(String),
}

// ============================================================================
// Body Matching Types
// ============================================================================

/// Matcher for request body
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum BodyMatcher {
    /// Match JSON body
    Json(JsonBodyMatcher),

    /// Match text/plain body
    Text(TextBodyMatcher),

    /// Match form data (application/x-www-form-urlencoded)
    Form(FormBodyMatcher),

    /// Match any body (just check presence)
    Any,

    /// Match empty body
    Empty,
}

/// JSON body matcher with multiple strategies
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct JsonBodyMatcher {
    /// Exact JSON match (deep equality)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<serde_json::Value>,

    /// Partial match: specified fields must match, others ignored
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<serde_json::Value>,

    /// If true with partial match, reject extra fields
    #[serde(default)]
    pub strict: bool,
}

/// Text body matcher
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TextBodyMatcher {
    /// Exact text match
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<String>,

    /// Contains substring
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,

    /// Regex pattern
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
}

/// Form data matcher
///
/// Field values share the query-parameter vocabulary ([`QueryParamValue`], #145):
/// a plain string is an exact match — what every mock written before this
/// accepted, and still means — while `{"regex": …}`, `"any"`, `{"contains": …}`
/// and `{"list": […]}` match the same ways a query parameter of the same
/// shape does, against every value a repeated field carried.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct FormBodyMatcher {
    /// Form fields that must match. A plain string means "equal"; the
    /// pattern forms are the query parameter ones — see [`QueryParamValue`].
    #[serde(default)]
    pub fields: HashMap<String, QueryParamValue>,

    /// If true, reject extra fields. A repeated field is one name, counted
    /// once — the way `strict` treats a repeated query parameter.
    #[serde(default)]
    pub strict: bool,
}

/// A stateful CRUD collection (#153, second PR): a tiny in-memory REST
/// backend behind `path`.
///
/// Declared on a mock whose `method`/`status`/`response` fields are ignored —
/// the collection *is* the behaviour. Expands to five routes:
///
/// - `GET <path>` — list rows
/// - `POST <path>` — create (assigns the next id), `201` + `Location`
/// - `GET <path>/:id` — one row or `404`
/// - `PUT`/`PATCH <path>/:id` — replace fields, `200` or `404`
/// - `DELETE <path>/:id` — remove, `204` or `404`
///
/// Backed by memory only: state lives in [`crate::handler::AppState`],
/// survives hot reload, and `POST /admin/reset` returns every collection to
/// its seed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CollectionConfig {
    /// Unique name — also the `mock_hits`/reset key.
    pub name: String,
    /// Base path of the collection, e.g. `/users`. Its five routes hang off
    /// it (`GET /users`, `POST /users`, `GET /users/:id`, …).
    pub path: String,
    /// The field inside each row that identifies it (`id`). Must be unique
    /// per row; created rows get a value assigned when they don't bring one.
    #[serde(default = "default_id_field")]
    pub id_field: String,
    /// Rows the collection starts with. Copied on reset.
    #[serde(default)]
    pub seed: Vec<serde_json::Value>,
    /// Optional validation and success response overrides for each operation.
    #[serde(default, skip_serializing_if = "CollectionOperations::is_empty")]
    pub operations: CollectionOperations,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct CollectionOperations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<CollectionOperation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub get: Option<CollectionOperation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create: Option<CollectionOperation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace: Option<CollectionOperation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<CollectionOperation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete: Option<CollectionOperation>,
}

impl CollectionOperations {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CollectionOperation {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<serde_json::Value>,
}

fn default_id_field() -> String {
    "id".to_string()
}

// ============================================================================
// Main Mock Configuration
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MockConfig {
    pub method: String,
    pub path: String,
    /// The HTTP status the mock serves. `0` when a mock doesn't declare one —
    /// which only a *collection* mock legitimately does (the collection
    /// defines its own statuses); a plain mock without a status is warned at
    /// load and served as 200, exactly like an out-of-range one.
    #[serde(default)]
    pub status: u16,

    /// The response body as JSON.
    ///
    /// Defaulted rather than required so a mock can serve its body from a
    /// [`MockConfig::response_file`] instead. With neither field present the
    /// value is `null`, which is what `"response": null` has always meant.
    #[serde(default)]
    pub response: serde_json::Value,

    /// A file whose bytes are the response body, resolved relative to the
    /// directory the mock file itself lives in.
    ///
    /// Mutually exclusive with a non-null `response`; the loader rejects a mock
    /// that sets both. See [`MockConfig::response_bytes`] for the bytes it
    /// resolves to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_file: Option<String>,

    /// Whether `{{...}}` templates inside a `response_file` body are rendered.
    ///
    /// Off by default, and ignored for binary content types: a PNG that happens
    /// to contain the bytes `{{` is a PNG, not a template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<bool>,

    /// Whether values interpolated into a templated `response_file` are escaped
    /// for the body's content type: JSON string escaping for JSON, entity
    /// escaping for XML/HTML, none for anything else. On unless set to `false`,
    /// which restores raw interpolation for a fixture that deliberately splices
    /// in pre-formed JSON or markup. Ignored without `"template": true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_escape: Option<bool>,

    /// The bytes of [`MockConfig::response_file`], read at load time.
    ///
    /// Loader-owned and skipped by serde in both directions: a mock file can't
    /// set it, and `/admin/mocks` won't dump a PDF into the dashboard. Reading
    /// at load time — and re-reading every hot-reload cycle — is what keeps
    /// request handling free of file I/O.
    #[serde(skip)]
    pub response_bytes: Option<Bytes>,

    #[serde(default = "default_consume_body")]
    pub consume_body: bool,

    /// Optional query parameter matcher
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_params: Option<QueryParamMatcher>,

    /// Optional header matcher
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HeaderMatcher>,

    /// Optional body matcher
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<BodyMatcher>,

    /// Optional custom response headers (names are case-insensitive)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_headers: Option<HashMap<String, String>>,

    /// Optional response delay: fixed ms or a {min, max} range
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<DelayConfig>,

    /// Optional stateful response sequence (one step consumed per request)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<Vec<SequenceStep>>,

    /// A fault to inject instead of the mock's normal response (#151):
    /// a connection reset, an empty or malformed body, a truncated body,
    /// a stall, or — with `probability` — a substituted status. When a
    /// sequence is configured, a step's own `fault` wins, exactly like
    /// `delay_ms`; see [`FaultConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<FaultConfig>,

    /// A stateful CRUD collection (#153): this mock declares an in-memory
    /// REST resource the handler serves directly. Everything else on the
    /// config (method, status, response, matchers) is ignored — the
    /// collection generates its own routes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<CollectionConfig>,

    /// Scenario tags this mock belongs to.
    ///
    /// Empty — the default, and the shape of every mock file written before
    /// this field existed — means "always matchable", so an untagged mock set
    /// behaves exactly as it did before scenarios were a thing. A mock with
    /// tags is matchable only while at least one of them is active; see
    /// [`MockConfig::is_active`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,

    /// Runtime toggle (`POST /admin/mocks/{id}/disable|enable`, #153): a
    /// disabled mock stays registered and listed but is never matched, the
    /// same effect a scenario filter that hides it would have. Off by
    /// default; file mocks never carry one unless written by hand (the same
    /// freedom `tags` has).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,

    /// Path of the file this mock was loaded from, filled in by the loader so
    /// `/admin/mocks` can name the file to edit. `None` for mocks built
    /// in-process (tests, generated fixtures) rather than read from disk; a
    /// value present in the mock JSON itself is overwritten at load time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,

    /// The element index within the source file, when that file is an array
    /// of mocks and this is one of its elements — `None` for a single-object
    /// mock file, the shape everything had before arrays existed.
    ///
    /// Loader-owned and skipped by serde, like [`MockConfig::source`]: the
    /// index is positional within the file, decided at parse time, and a
    /// value written into the mock file by hand must not be able to claim it.
    /// It is the best identity a mock in an array has — which is also its
    /// documented weakness: reordering elements resets their sequence state,
    /// the way renaming a file does for whole files.
    #[serde(skip)]
    pub source_index: Option<usize>,
}

impl MockConfig {
    /// The source as a human reads it: the file path, plus a `#index` suffix
    /// when the mock is one element of an array file — `orders.json#2`.
    ///
    /// This is what `/admin/mocks`, match explanations, validator findings,
    /// and the shadowed-mock warnings all report, answering "where do I go
    /// to change this?" at element granularity.
    pub fn source_label(&self) -> Option<String> {
        match (&self.source, self.source_index) {
            (Some(source), Some(index)) => Some(format!("{}#{}", source, index)),
            (Some(source), None) => Some(source.clone()),
            (None, _) => None,
        }
    }
}

/// Response delay configuration: a fixed duration or a random range
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DelayConfig {
    Fixed(u64),
    Range { min: u64, max: u64 },
}

impl DelayConfig {
    /// Resolve the configured delay to a concrete duration in milliseconds
    pub fn resolve(&self) -> u64 {
        match self {
            DelayConfig::Fixed(ms) => *ms,
            DelayConfig::Range { min, max } => {
                if max <= min {
                    *min
                } else {
                    rand::rng().random_range(*min..=*max)
                }
            }
        }
    }
}

// ============================================================================
// Fault Injection (#151)
// ============================================================================

/// The kind of fault a [`FaultConfig`] injects — one of six client-facing
/// failure modes a well-behaved mock could never produce on its own:
/// a response that is slow or merely well-formed is not one of them; a
/// response that is not valid HTTP at all is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    /// Drop the connection with no response at all — not even a status line.
    /// Exercises a client's transport-layer error handling: connection error
    /// classification, retry-on-reset logic.
    ConnectionReset,
    /// Answer with headers only and an empty body (`Content-Length: 0`).
    /// Exercises empty-body handling in a client that expects a document.
    EmptyResponse,
    /// Send normal headers with `Content-Type: application/json` and a body
    /// that is not valid JSON. Exercises the client's parser error path.
    MalformedBody,
    /// Advertise the body's full `Content-Length`, send a prefix, then close.
    /// Exercises partial-read and incomplete-transfer detection.
    TruncatedBody,
    /// Accept the request and never answer. Bounded by `duration_ms` when
    /// given — the connection is still then closed with no bytes sent — and
    /// unbounded otherwise, until the client gives up.
    Stall,
    /// Serve a different status (and optionally a different body) than the
    /// mock declares — the "fails 10 % of the time with a 503" case.
    Status,
}

/// A fault a mock injects instead of (or probabilistically on top of) its
/// normal response, at the mock level or per [`SequenceStep`].
///
/// ```json
/// "fault": {
///   "type": "status",
///   "status": 503,
///   "probability": 0.25,
///   "response": {"error": "unavailable"}
/// }
/// ```
///
/// All fault types accept `probability` (the chance the fault fires on a
/// given request, default `1.0` — always) and `seed`. With a `seed`, the
/// draw for request *n* of a mock is derived from `seed + n`, the same
/// sequence of requests produces the same pattern across server restarts,
/// and probabilistic fault tests become reproducible. Without one, the draw
/// comes from the same global source `delay_ms` ranges sample.
///
/// Fields beyond `probability`/`seed` belong to one kind each: `status` and
/// `response` to [`FaultKind::Status`] (`response` falls back to the mock's
/// own body), `duration_ms` to [`FaultKind::Stall`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaultConfig {
    /// Which failure mode to inject.
    #[serde(rename = "type")]
    pub kind: FaultKind,

    /// The chance this fault fires on a given request, in `0.0..=1.0`.
    /// Defaults to `1.0`: a fault is deterministic unless asked to gamble.
    #[serde(default = "default_fault_probability")]
    pub probability: f64,

    /// Reproducible-run seed; see the struct docs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,

    /// The status [`FaultKind::Status`] substitutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,

    /// The body [`FaultKind::Status`] substitutes, as JSON. Absent keeps the
    /// mock's normal body under the substituted status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<serde_json::Value>,

    /// How long [`FaultKind::Stall`] holds the connection before closing it
    /// with nothing sent. Absent stalls until the client gives up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// [`FaultConfig::probability`] when a fault does not state one.
fn default_fault_probability() -> f64 {
    1.0
}

impl FaultConfig {
    /// Whether the fault fires for this request: draw a uniform sample from
    /// `[0, 1)` — from the mock's seeded stream when `seed` is set (position
    /// `draw_index`, the mock's request count so far, so patterns repeat
    /// across restarts), otherwise from the global source `delay_ms` ranges
    /// share — and fire when it lands under `probability`.
    ///
    /// `probability` of `0.0` never fires and `1.0` always does, because the
    /// sample is drawn from `[0, 1)`.
    pub fn fires(&self, draw_index: u64) -> bool {
        let roll = match self.seed {
            Some(seed) => {
                use rand::SeedableRng;
                let mut rng = rand::rngs::StdRng::seed_from_u64(seed.wrapping_add(draw_index));
                rng.random::<f64>()
            }
            None => rand::rng().random::<f64>(),
        };
        roll < self.probability
    }

    /// A short label for logs and `match_explanation`: the kind, plus the
    /// parts a reader needs to reconstruct what the client saw.
    pub fn label(&self) -> String {
        match self.kind {
            FaultKind::ConnectionReset => "connection_reset".to_string(),
            FaultKind::EmptyResponse => "empty_response".to_string(),
            FaultKind::MalformedBody => "malformed_body".to_string(),
            FaultKind::TruncatedBody => "truncated_body".to_string(),
            FaultKind::Status => format!("status {}", self.status.unwrap_or(200)),
            FaultKind::Stall => match self.duration_ms {
                Some(ms) => format!("stall {ms}ms"),
                None => "stall".to_string(),
            },
        }
    }

    /// What is wrong with this config, or `None` when a server could serve
    /// every behaviour it declares. Kept next to the struct so the loader,
    /// `mimic validate`, and runtime mock registration cannot drift apart on
    /// the rules: probabilities outside `0.0..=1.0` (including NaN), a
    /// `status` fault without a valid substitute status, and a stall bound.
    pub fn validate(&self) -> Option<String> {
        if !(0.0..=1.0).contains(&self.probability) {
            return Some(format!(
                "fault `probability` must be within 0.0 and 1.0 (got {})",
                self.probability
            ));
        }
        if self.kind == FaultKind::Status {
            match self.status {
                Some(status) if crate::types::is_valid_status(status) => {}
                Some(status) => {
                    return Some(format!(
                        "fault type `status` declares status {}, which is not a valid \
                         HTTP status code (100-599)",
                        status
                    ));
                }
                None => {
                    return Some(
                        "fault type `status` requires a `status` field: the code to \
                         substitute"
                            .to_string(),
                    );
                }
            }
        }
        None
    }
}

/// One step in a stateful response sequence
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SequenceStep {
    pub status: u16,

    /// This step's body as JSON. Defaulted for the same reason
    /// [`MockConfig::response`] is: a step can serve a file instead.
    #[serde(default)]
    pub response: serde_json::Value,

    /// A file whose bytes are this step's body, resolved exactly like
    /// [`MockConfig::response_file`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_file: Option<String>,

    /// Whether templates inside this step's file body are rendered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<bool>,

    /// Escaping switch for this step's templated file body; see
    /// [`MockConfig::template_escape`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_escape: Option<bool>,

    /// A fault this step injects when its turn comes, instead of this
    /// step's own status/response. When a step declares none, the mock's
    /// top-level `fault` applies to the step too — the same precedence
    /// `delay_ms` follows — so an "ok, ok, reset, ok" pattern is written by
    /// putting the fault on the one step and leaving the mock-level fault
    /// off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<FaultConfig>,

    /// The bytes of this step's `response_file`, read at load time.
    #[serde(skip)]
    pub response_bytes: Option<Bytes>,

    /// Optional delay applied before returning this step's response
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u64>,

    /// If true, the sequence stops advancing at this step
    #[serde(default)]
    pub repeat: bool,
}

fn default_consume_body() -> bool {
    false
}

/// Check if a mock has any advanced matchers
impl MockConfig {
    #[allow(dead_code)]
    pub fn has_advanced_matchers(&self) -> bool {
        self.query_params.is_some() || self.headers.is_some() || self.body.is_some()
    }

    /// Whether this mock's file body, or any of its steps', is templated *and*
    /// reads from the request body — the one thing that makes a file-backed
    /// mock need the request body it would otherwise skip reading.
    pub fn file_body_references_request_body(&self) -> bool {
        fn references(bytes: Option<&Bytes>, template: Option<bool>) -> bool {
            template.unwrap_or(false)
                && bytes.is_some_and(|b| {
                    std::str::from_utf8(b).is_ok_and(crate::template::text_references_body)
                })
        }

        references(self.response_bytes.as_ref(), self.template)
            || self
                .sequence
                .iter()
                .flatten()
                .any(|step| references(step.response_bytes.as_ref(), step.template))
    }

    /// Whether this mock can be matched under the given scenario selection.
    ///
    /// `active` is the set of currently active tags, or `None` when no
    /// scenario filter is configured at all. Two rules, both chosen so that
    /// adding the feature can't change what an existing mock set serves:
    ///
    /// - an untagged mock is always active, filter or no filter;
    /// - a tagged mock is active only when the filter is off, or when one of
    ///   its tags is in the active set (exact, case-sensitive match).
    pub fn is_active(&self, active: Option<&HashSet<String>>) -> bool {
        // A runtime-disabled mock (#153) is invisible to matching exactly as
        // a tag-filtered one is: loaded, listed, never served.
        if self.disabled.unwrap_or(false) {
            return false;
        }
        match active {
            None => true,
            Some(active_tags) => {
                self.tags.is_empty() || self.tags.iter().any(|tag| active_tags.contains(tag))
            }
        }
    }
}

pub type MockStore = Arc<RwLock<HashMap<String, Vec<MockConfig>>>>;

/// The scenario selection shared by the server: the set of active tags, or
/// `None` for "no filter, every mock is matchable" — the default, so a server
/// started without `MIMIC_ACTIVE_TAGS` behaves like one built before tags
/// existed. Wrapped in the same `RwLock` discipline as [`MockStore`] so
/// `POST /admin/scenario` can swap scenarios without racing in-flight matching.
pub type ActiveTags = Arc<RwLock<Option<HashSet<String>>>>;

/// Parse the comma-separated tag list from `MIMIC_ACTIVE_TAGS` (or a
/// `/admin/scenario` request) into a scenario selection.
///
/// Tags are trimmed and empties dropped, so `"a, b,"` is the two tags `a` and
/// `b`. A list that ends up with no tags at all means "no filter" (`None`),
/// which is what makes `MIMIC_ACTIVE_TAGS=` and an unset variable equivalent,
/// and lets `POST /admin/scenario {"tags": []}` clear the filter.
pub fn parse_active_tags<I, S>(tags: I) -> Option<HashSet<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let parsed: HashSet<String> = tags
        .into_iter()
        .flat_map(|tag| {
            tag.as_ref()
                .split(',')
                .map(|part| part.trim().to_string())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
        })
        .collect();

    (!parsed.is_empty()).then_some(parsed)
}

// ============================================================================
// Stable Mock Identity
// ============================================================================

/// What tells one mock apart from the others registered under the same
/// `METHOD:/path`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MockOrigin {
    /// The file the mock was loaded from, plus its element index when that
    /// file held an array of mocks (`orders.json`, element `2`). Stable for
    /// as long as the file is, which is exactly the lifetime the state keyed
    /// by it should have. The index is positional within the file, so
    /// reordering elements resets their state — the whole-file equivalent of
    /// renaming a file being "correctly loses identity".
    Source(String, Option<usize>),
    /// Position in the bucket, for a mock built in-process — tests, generated
    /// fixtures — with no file behind it. Carries the old semantics for the
    /// only case that can't do better.
    Position(usize),
}

/// A stable identity for one loaded mock.
///
/// State that has to outlive a hot reload — sequence positions, hit counts —
/// is keyed by this rather than by a mock's position in its bucket. The mock
/// map is rebuilt from scratch every reload cycle, so a position is a
/// statement about *this* cycle's vector: add a file that sorts earlier under
/// the same `METHOD:/path` and position 0 silently starts naming a different
/// mock, handing it a half-consumed sequence and another mock's hit count.
///
/// The file path is the stable half — for an array file, `path#index`, so two
/// mocks in one file keep separate counters the way two files would. A mock
/// keeps its identity when a sibling appears or disappears, and loses it —
/// correctly — when its own file is renamed or deleted, or its element moves
/// to a different position.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MockIdentity {
    /// The registration key, `METHOD:/declared/path`. For a pattern mock this
    /// is the declared template (`GET:/users/:id`), not the concrete request
    /// path, so one sequence is shared across every id — as it always was.
    pub key: String,
    pub origin: MockOrigin,
}

impl MockIdentity {
    /// The identity of `mock`, registered under `key` at position `index`.
    pub fn of(mock: &MockConfig, key: &str, index: usize) -> Self {
        Self {
            key: key.to_string(),
            origin: match mock.source.as_deref() {
                Some(source) => MockOrigin::Source(source.to_string(), mock.source_index),
                None => MockOrigin::Position(index),
            },
        }
    }

    /// The method half of the registration key.
    pub fn method(&self) -> &str {
        self.key.split_once(':').map_or("", |(method, _)| method)
    }

    /// The declared path half of the registration key.
    pub fn path(&self) -> &str {
        self.key
            .split_once(':')
            .map_or(self.key.as_str(), |(_, path)| path)
    }

    /// The file this mock came from — with a `#index` suffix when it is one
    /// element of an array file (`orders.json#2`) — if it came from one.
    pub fn source(&self) -> Option<String> {
        match &self.origin {
            MockOrigin::Source(source, element) => match element {
                Some(index) => Some(format!("{}#{}", source, index)),
                None => Some(source.clone()),
            },
            MockOrigin::Position(_) => None,
        }
    }

    /// A human-readable rendering for the admin API, e.g.
    /// `POST:/orders @ mocks/orders_flow.json#2`.
    pub fn label(&self) -> String {
        match self.source() {
            Some(source) => format!("{} @ {}", self.key, source),
            None => format!("{}#{}", self.key, self.origin_position()),
        }
    }

    /// The position behind a [`MockOrigin::Position`] origin; `0` is never
    /// meaningful for a `Source` origin.
    fn origin_position(&self) -> usize {
        match &self.origin {
            MockOrigin::Position(index) => *index,
            MockOrigin::Source(..) => 0,
        }
    }
}

/// Per-mock sequence call counters, keyed by a mock's stable identity so a
/// hot reload can't hand one mock's position to another.
pub type SequenceCounters = Arc<RwLock<HashMap<MockIdentity, usize>>>;

// ============================================================================
// Request History Types
// ============================================================================

/// A recorded incoming request and its outcome.
///
/// Every field added after `response_status` is `#[serde(default)]`, so a
/// request log captured by an older Mimic still deserializes here and an
/// existing consumer of `/admin/requests` keeps seeing the shape it knows —
/// the new keys are simply absent when there's nothing to report.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestRecord {
    pub id: u64,
    pub timestamp: String,
    pub method: String,
    pub path: String,
    /// Every value each query parameter carried, in the order the client
    /// sent them. A key sent once is still a single-element list — see #108:
    /// this used to collapse a repeated key to its last value, which
    /// misreported what the client actually sent.
    #[serde(deserialize_with = "deserialize_query_params_compat")]
    pub query_params: HashMap<String, Vec<String>>,
    pub headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_mock: Option<String>,
    pub response_status: u16,

    /// The response body actually served, truncated past
    /// [`crate::handler::max_recorded_body_size`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,

    /// The response headers actually served, with sensitive values redacted.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub response_headers: HashMap<String, String>,

    /// Score the winning mock earned, as computed by the matcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_score: Option<u32>,

    /// Values captured from the winning mock's path pattern (`/users/:id`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub path_params: HashMap<String, String>,

    /// Why this mock won, or — for an unmatched request — why each candidate
    /// was rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_explanation: Option<String>,

    /// Wall-clock milliseconds from the request being received to the
    /// response being handed back — a matched mock's `delay_ms` included.
    /// `None` only for entries deserialized from a log written by a Mimic
    /// older than #149.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// The in-memory request log. A deque, because the bounded log drops its oldest
/// entry on nearly every request once full; from the front of a `Vec` that
/// meant moving every other record, under the write lock, per request.
pub type RequestLog = Arc<tokio::sync::RwLock<std::collections::VecDeque<RequestRecord>>>;

/// Accepts either shape `RequestRecord::query_params` has ever had on disk:
/// the pre-#108 `{"page": "1"}` (one value per key, the last one the client
/// sent) or the current `{"page": ["1"]}` (every value, in order) — so a
/// request log written by an older Mimic still deserializes, per this
/// struct's own compatibility promise.
fn deserialize_query_params_compat<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }

    let raw: HashMap<String, OneOrMany> = HashMap::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|(key, value)| {
            let values = match value {
                OneOrMany::One(single) => vec![single],
                OneOrMany::Many(many) => many,
            };
            (key, values)
        })
        .collect())
}

/// True if `value` reads as an affirmative — in a query string
/// (`?unmatched_only=1`) or an environment variable (`MIMIC_CORS=true`).
///
/// An absent or empty value is false, so `?unmatched_only=` behaves like "off"
/// rather than failing the whole request.
pub fn is_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// A lock test threads hold while mutating, or asserting against, a process
/// environment variable.
///
/// `cargo test` runs a binary's tests on parallel threads in one process, and
/// [`std::env::set_var`] mutates state every other test sees. A test that
/// flips `MIMIC_HEAD_FROM_GET` to `false`, say, would otherwise race any
/// concurrently running test that relies on the enabled default. Holding this
/// lock across both the mutating test and the tests that depend on the
/// default serializes exactly that group.
///
/// The mutex is tokio's rather than [`std::sync::Mutex`] because the group
/// mixes async tests, whose guards stay held across `.await` as the request
/// runs, with plain sync tests, which take it via
/// [`tokio::sync::Mutex::blocking_lock`] — a std guard held across an await
/// is exactly what `clippy::await_holding_lock` rejects, and rightly: the
/// guard the async tests keep is this one, a lock used only by tests, guarded
/// here by an async-aware type instead of an allow-list.
#[cfg(test)]
pub(crate) fn env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// True when `status` is a value Mimic can actually put on the wire as the
/// HTTP status line: 100–599, the range `StatusCode::from_u16` accepts *and*
/// that a real HTTP response can carry. A mock outside it is served as
/// `200 OK` (see [`crate::handler`]'s fallback), so this is what the loader
/// and `/admin/mocks` use to flag it rather than let the two silently
/// disagree.
pub fn is_valid_status(status: u16) -> bool {
    (100..=599).contains(&status)
}

/// Create a lookup key from method and path (without query string)
pub fn create_mock_key(method: &str, path: &str) -> String {
    if crate::matcher::has_optional_final_segment(path) {
        return format!("{}:{}", method.to_uppercase(), path);
    }
    create_request_key(method, path)
}

pub(crate) fn create_request_key(method: &str, path: &str) -> String {
    // Strip query string if present for the key.
    let path_only = path.split('?').next().unwrap_or(path);
    format!("{}:{}", method.to_uppercase(), path_only)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_mock_key() {
        assert_eq!(create_mock_key("get", "/users"), "GET:/users");
        assert_eq!(create_mock_key("POST", "/login"), "POST:/login");
        assert_eq!(
            create_mock_key("put", "/api/v1/products"),
            "PUT:/api/v1/products"
        );
    }

    #[test]
    fn test_create_mock_key_lowercase_conversion() {
        assert_eq!(create_mock_key("get", "/test"), "GET:/test");
        assert_eq!(create_mock_key("post", "/test"), "POST:/test");
        assert_eq!(create_mock_key("delete", "/test"), "DELETE:/test");
        assert_eq!(create_mock_key("patch", "/test"), "PATCH:/test");
    }

    #[test]
    fn test_create_mock_key_with_query_params() {
        // Query string should be stripped from the key
        assert_eq!(
            create_mock_key("GET", "/users?page=1&limit=10"),
            "GET:/users"
        );
    }

    #[test]
    fn test_create_mock_key_with_special_chars() {
        assert_eq!(create_mock_key("GET", "/users/123"), "GET:/users/123");
        assert_eq!(create_mock_key("GET", "/api/v1/users"), "GET:/api/v1/users");
        assert_eq!(create_mock_key("GET", "/users-list"), "GET:/users-list");
    }

    #[test]
    fn test_mock_config_serialization() {
        let json = r#"{
            "method": "GET",
            "path": "/test",
            "status": 200,
            "response": {"message": "success"}
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "GET");
        assert_eq!(config.path, "/test");
        assert_eq!(config.status, 200);
    }

    #[test]
    fn test_mock_config_deserialization() {
        let config = MockConfig {
            method: "POST".to_string(),
            path: "/api/users".to_string(),
            status: 201,
            response: serde_json::json!({"id": 1, "name": "Alice"}),
            consume_body: true,
            query_params: None,
            headers: None,
            body: None,
            delay_ms: None,
            response_headers: None,
            source: None,
            source_index: None,
            disabled: None,
            collection: None,
            sequence: None,
            tags: Vec::new(),
            response_file: None,
            template: None,
            response_bytes: None,
            template_escape: None,
            fault: None,
        };

        let json = serde_json::to_string(&config).unwrap();
        let deserialized: MockConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.method, "POST");
        assert_eq!(deserialized.path, "/api/users");
        assert_eq!(deserialized.status, 201);
        assert_eq!(deserialized.response["id"], 1);
    }

    #[test]
    fn test_mock_config_with_null_response() {
        let json = r#"{
            "method": "DELETE",
            "path": "/users/1",
            "status": 204,
            "response": null
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "DELETE");
        assert_eq!(config.status, 204);
        assert!(config.response.is_null());
    }

    #[test]
    fn test_mock_config_with_array_response() {
        let json = r#"{
            "method": "GET",
            "path": "/users",
            "status": 200,
            "response": [{"id": 1}, {"id": 2}]
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(config.response.is_array());
        assert_eq!(config.response.as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_mock_config_with_nested_response() {
        let json = r#"{
            "method": "GET",
            "path": "/api/data",
            "status": 200,
            "response": {
                "data": {
                    "user": {
                        "id": 1,
                        "profile": {
                            "name": "Alice"
                        }
                    }
                }
            }
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.response["data"]["user"]["profile"]["name"], "Alice");
    }

    #[test]
    fn test_mock_config_clone() {
        let config = MockConfig {
            method: "GET".to_string(),
            path: "/test".to_string(),
            status: 200,
            response: serde_json::json!({"test": true}),
            consume_body: true,
            query_params: None,
            headers: None,
            body: None,
            delay_ms: None,
            response_headers: None,
            source: None,
            source_index: None,
            disabled: None,
            collection: None,
            sequence: None,
            tags: Vec::new(),
            response_file: None,
            template: None,
            response_bytes: None,
            template_escape: None,
            fault: None,
        };

        let cloned = config.clone();
        assert_eq!(cloned.method, config.method);
        assert_eq!(cloned.path, config.path);
        assert_eq!(cloned.status, config.status);
    }

    #[tokio::test]
    async fn test_mock_store_operations() {
        let mut map = HashMap::new();
        map.insert(
            "GET:/test".to_string(),
            vec![MockConfig {
                method: "GET".to_string(),
                path: "/test".to_string(),
                status: 200,
                response: serde_json::json!({}),
                consume_body: true,
                query_params: None,
                headers: None,
                body: None,
                delay_ms: None,
                response_headers: None,
                source: None,
                source_index: None,
                disabled: None,
                collection: None,
                sequence: None,
                tags: Vec::new(),
                response_file: None,
                template: None,
                response_bytes: None,
                template_escape: None,
                fault: None,
            }],
        );

        let store: MockStore = Arc::new(RwLock::new(map));
        let mocks = store.read().await;
        assert_eq!(mocks.len(), 1);
        assert_eq!(mocks["GET:/test"].len(), 1);
        assert!(mocks.contains_key("GET:/test"));
        assert!(!mocks.contains_key("POST:/test"));
    }

    #[test]
    fn test_mock_config_with_consume_body_true() {
        let json = r#"{
            "method": "POST",
            "path": "/upload",
            "status": 200,
            "response": {"uploaded": true},
            "consume_body": true
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "POST");
        assert_eq!(config.path, "/upload");
        assert_eq!(config.status, 200);
        assert!(config.consume_body);
    }

    #[test]
    fn test_mock_config_with_consume_body_false() {
        let json = r#"{
            "method": "POST",
            "path": "/no-consume",
            "status": 200,
            "response": {"message": "ok"},
            "consume_body": false
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "POST");
        assert_eq!(config.path, "/no-consume");
        assert!(!config.consume_body);
    }

    #[test]
    fn test_mock_config_without_consume_body_defaults_to_false() {
        // Test that consume_body defaults to false when not specified in JSON
        let json = r#"{
            "method": "POST",
            "path": "/default",
            "status": 201,
            "response": {"created": true}
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "POST");
        assert_eq!(config.path, "/default");
        assert_eq!(config.status, 201);
        assert!(!config.consume_body); // Should default to false (fast by default)
    }

    #[test]
    fn test_mock_config_serialization_with_consume_body() {
        let config = MockConfig {
            method: "POST".to_string(),
            path: "/test".to_string(),
            status: 200,
            response: serde_json::json!({"test": true}),
            consume_body: false,
            query_params: None,
            headers: None,
            body: None,
            delay_ms: None,
            response_headers: None,
            source: None,
            source_index: None,
            disabled: None,
            collection: None,
            sequence: None,
            tags: Vec::new(),
            response_file: None,
            template: None,
            response_bytes: None,
            template_escape: None,
            fault: None,
        };

        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"consume_body\":false"));
    }

    #[test]
    fn test_mock_config_with_query_params() {
        let json = r#"{
            "method": "GET",
            "path": "/search",
            "status": 200,
            "response": {"results": []},
            "query_params": {
                "params": {
                    "q": "test",
                    "page": "1"
                },
                "strict": false
            }
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "GET");
        assert!(config.query_params.is_some());
        let qp = config.query_params.unwrap();
        assert_eq!(qp.params.len(), 2);
        assert!(!qp.strict);
    }

    #[test]
    fn test_mock_config_with_headers() {
        let json = r#"{
            "method": "GET",
            "path": "/protected",
            "status": 200,
            "response": {"data": "secret"},
            "headers": {
                "required": {
                    "authorization": "Bearer token123"
                },
                "forbidden": ["x-debug"],
                "strict": false
            }
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "GET");
        assert!(config.headers.is_some());
        let h = config.headers.unwrap();
        assert_eq!(h.required.len(), 1);
        assert_eq!(h.forbidden.len(), 1);
    }

    #[test]
    fn test_mock_config_with_json_body_matcher() {
        let json = r#"{
            "method": "POST",
            "path": "/login",
            "status": 200,
            "response": {"token": "abc"},
            "body": {
                "type": "json",
                "partial": {"username": "admin"}
            }
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.method, "POST");
        assert!(config.body.is_some());
    }

    #[test]
    fn test_mock_config_has_advanced_matchers() {
        let simple = MockConfig {
            method: "GET".to_string(),
            path: "/test".to_string(),
            status: 200,
            response: serde_json::json!({}),
            consume_body: false,
            query_params: None,
            headers: None,
            body: None,
            delay_ms: None,
            response_headers: None,
            source: None,
            source_index: None,
            disabled: None,
            collection: None,
            sequence: None,
            tags: Vec::new(),
            response_file: None,
            template: None,
            response_bytes: None,
            template_escape: None,
            fault: None,
        };
        assert!(!simple.has_advanced_matchers());

        let with_query = MockConfig {
            method: "GET".to_string(),
            path: "/test".to_string(),
            status: 200,
            response: serde_json::json!({}),
            consume_body: false,
            query_params: Some(QueryParamMatcher::default()),
            headers: None,
            body: None,
            delay_ms: None,
            response_headers: None,
            source: None,
            source_index: None,
            disabled: None,
            collection: None,
            sequence: None,
            tags: Vec::new(),
            response_file: None,
            template: None,
            response_bytes: None,
            template_escape: None,
            fault: None,
        };
        assert!(with_query.has_advanced_matchers());
    }

    #[test]
    fn test_sequence_deserialization() {
        let json = r#"{
            "method": "POST",
            "path": "/api/submit",
            "status": 200,
            "response": {"ok": true},
            "sequence": [
                { "status": 200, "response": { "ok": true } },
                { "status": 429, "response": { "error": "rate limited" }, "delay_ms": 0 },
                { "status": 200, "response": { "ok": true }, "repeat": true }
            ]
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        let steps = config.sequence.unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].status, 200);
        assert!(!steps[0].repeat);
        assert_eq!(steps[1].status, 429);
        assert_eq!(steps[1].delay_ms, Some(0));
        assert_eq!(steps[1].response["error"], "rate limited");
        assert!(steps[2].repeat);
    }

    #[test]
    fn test_sequence_step_defaults() {
        let json = r#"{ "status": 503, "response": {"error": "unavailable"} }"#;
        let step: SequenceStep = serde_json::from_str(json).unwrap();
        assert_eq!(step.status, 503);
        assert_eq!(step.delay_ms, None);
        assert!(!step.repeat);
    }

    #[test]
    fn test_response_headers_deserialization() {
        let json = r#"{
            "method": "GET",
            "path": "/data.xml",
            "status": 200,
            "response_headers": {
                "Content-Type": "application/xml; charset=utf-8",
                "Cache-Control": "no-cache",
                "X-Custom-Header": "my-value"
            },
            "response": "<users><user id=\"1\"/></users>"
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        let headers = config.response_headers.unwrap();
        assert_eq!(headers.len(), 3);
        assert_eq!(
            headers.get("Content-Type").map(String::as_str),
            Some("application/xml; charset=utf-8")
        );
        assert_eq!(
            headers.get("X-Custom-Header").map(String::as_str),
            Some("my-value")
        );
    }

    #[test]
    fn test_mock_config_without_response_headers_backward_compat() {
        let json = r#"{
            "method": "GET",
            "path": "/users",
            "status": 200,
            "response": {"users": []}
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(config.response_headers.is_none());

        // Serialized output must omit the field so round-trips stay clean
        let serialized = serde_json::to_string(&config).unwrap();
        assert!(!serialized.contains("response_headers"));
    }

    #[test]
    fn test_delay_config_fixed_deserialization() {
        let json = r#"{
            "method": "GET",
            "path": "/slow",
            "status": 200,
            "delay_ms": 500,
            "response": {"data": "finally here"}
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(matches!(config.delay_ms, Some(DelayConfig::Fixed(500))));
    }

    #[test]
    fn test_delay_config_range_deserialization() {
        let json = r#"{
            "method": "GET",
            "path": "/flaky",
            "status": 200,
            "delay_ms": { "min": 100, "max": 3000 },
            "response": {"data": "..."}
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(matches!(
            config.delay_ms,
            Some(DelayConfig::Range {
                min: 100,
                max: 3000
            })
        ));
    }

    #[test]
    fn test_delay_config_resolve_fixed() {
        assert_eq!(DelayConfig::Fixed(250).resolve(), 250);
        assert_eq!(DelayConfig::Fixed(0).resolve(), 0);
    }

    #[test]
    fn test_delay_config_resolve_range_within_bounds() {
        let delay = DelayConfig::Range { min: 10, max: 20 };
        for _ in 0..100 {
            let ms = delay.resolve();
            assert!((10..=20).contains(&ms), "sampled {} outside 10..=20", ms);
        }
    }

    #[test]
    fn test_delay_config_resolve_range_degenerate() {
        // min == max resolves to that value
        assert_eq!(DelayConfig::Range { min: 50, max: 50 }.resolve(), 50);
        // Inverted range must not panic; resolves to min
        assert_eq!(DelayConfig::Range { min: 100, max: 10 }.resolve(), 100);
    }

    #[test]
    fn test_mock_config_without_delay_backward_compat() {
        let json = r#"{
            "method": "GET",
            "path": "/users",
            "status": 200,
            "response": {"users": []}
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(config.delay_ms.is_none());

        // Serialized output must omit the field so round-trips stay clean
        let serialized = serde_json::to_string(&config).unwrap();
        assert!(!serialized.contains("delay_ms"));
    }

    #[test]
    fn test_mock_config_without_sequence_backward_compat() {
        let json = r#"{
            "method": "GET",
            "path": "/users",
            "status": 200,
            "response": {"users": []}
        }"#;

        let config: MockConfig = serde_json::from_str(json).unwrap();
        assert!(config.sequence.is_none());

        // Serialized output must omit the field so round-trips stay clean
        let serialized = serde_json::to_string(&config).unwrap();
        assert!(!serialized.contains("sequence"));
    }

    // ========================================================================
    // FaultConfig (#151)
    // ========================================================================

    #[test]
    fn test_fault_config_defaults() {
        let json = r#"{"type": "connection_reset"}"#;
        let fault: FaultConfig = serde_json::from_str(json).unwrap();
        assert_eq!(fault.kind, FaultKind::ConnectionReset);
        // Default probability is 1.0: a fault fires unless told to gamble
        assert_eq!(fault.probability, 1.0);
        assert_eq!(fault.seed, None);
        assert_eq!(fault.status, None);
        assert_eq!(fault.response, None);
        assert_eq!(fault.duration_ms, None);

        // Absent fields do not leak back onto the wire
        let serialized = serde_json::to_string(&fault).unwrap();
        assert!(!serialized.contains("seed"), "{serialized}");
        assert!(!serialized.contains("status "), "{serialized}");
    }

    #[test]
    fn test_fault_config_all_kinds_parse() {
        for kind in [
            "connection_reset",
            "empty_response",
            "malformed_body",
            "truncated_body",
            "stall",
            "status",
        ] {
            let json = format!(r#"{{"type": "{}"}}"#, kind);
            let fault: FaultConfig = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("{} should parse: {}", kind, e));
            assert_eq!(fault.probability, 1.0, "{}", kind);
        }
    }

    #[test]
    fn test_fault_config_unknown_type_is_a_parse_error() {
        let json = r#"{"type": "conection_reset"}"#;
        let parsed: Result<FaultConfig, _> = serde_json::from_str(json);
        assert!(parsed.is_err(), "a misspelled fault type must not parse");
    }

    #[test]
    fn test_fault_config_status_fault_fields() {
        let json = r#"{
            "type": "status",
            "status": 503,
            "probability": 0.25,
            "response": {"error": "unavailable"}
        }"#;
        let fault: FaultConfig = serde_json::from_str(json).unwrap();
        assert_eq!(fault.kind, FaultKind::Status);
        assert_eq!(fault.status, Some(503));
        assert_eq!(
            fault.response,
            Some(serde_json::json!({"error": "unavailable"}))
        );
        assert_eq!(fault.label(), "status 503");
    }

    #[test]
    fn test_fault_config_stall_duration() {
        let fault: FaultConfig =
            serde_json::from_str(r#"{"type":"stall","duration_ms":500}"#).unwrap();
        assert_eq!(fault.duration_ms, Some(500));
        assert_eq!(fault.label(), "stall 500ms");
        let unbounded: FaultConfig = serde_json::from_str(r#"{"type":"stall"}"#).unwrap();
        assert_eq!(unbounded.duration_ms, None);
        assert_eq!(unbounded.label(), "stall");
    }

    #[test]
    fn test_fault_fires_always_and_never_at_the_bounds() {
        let always = FaultConfig {
            kind: FaultKind::ConnectionReset,
            probability: 1.0,
            seed: None,
            status: None,
            response: None,
            duration_ms: None,
        };
        let never = FaultConfig {
            kind: FaultKind::ConnectionReset,
            probability: 0.0,
            seed: None,
            status: None,
            response: None,
            duration_ms: None,
        };
        for draw_index in 0..100 {
            assert!(always.fires(draw_index), "1.0 must always fire");
            assert!(!never.fires(draw_index), "0.0 must never fire");
        }
    }

    #[test]
    fn test_fault_seeded_draws_are_reproducible() {
        let fault = FaultConfig {
            kind: FaultKind::ConnectionReset,
            probability: 0.5,
            seed: Some(42),
            status: None,
            response: None,
            duration_ms: None,
        };
        let first_run: Vec<bool> = (0..64).map(|index| fault.fires(index)).collect();
        let second_run: Vec<bool> = (0..64).map(|index| fault.fires(index)).collect();
        assert_eq!(first_run, second_run, "same seed, same pattern");

        // A deterministic stream of 50/50 draws still lands near half over
        // a run of 64: generous bounds only, the point is the pattern holds.
        let fired = first_run.iter().filter(|fired| **fired).count();
        assert!(
            (8..=56).contains(&fired),
            "seeded 50/50 fires {fired}/64 — suspicious"
        );

        let other = FaultConfig {
            seed: Some(43),
            ..fault.clone()
        };
        let third_run: Vec<bool> = (0..64).map(|index| other.fires(index)).collect();
        assert_ne!(first_run, third_run, "a different seed draws differently");
    }

    #[test]
    fn test_fault_validate_rejects_probabilities_out_of_range() {
        for probability in [-0.1, 1.5, f64::NAN] {
            let fault = FaultConfig {
                kind: FaultKind::ConnectionReset,
                probability,
                seed: None,
                status: None,
                response: None,
                duration_ms: None,
            };
            let problem = fault
                .validate()
                .unwrap_or_else(|| panic!("probability {probability} must be rejected"));
            assert!(problem.contains("probability"), "{}", problem);
        }
        let one = FaultConfig {
            kind: FaultKind::Status,
            probability: 1.0,
            seed: None,
            status: Some(503),
            response: None,
            duration_ms: None,
        };
        assert_eq!(one.validate(), None);
    }

    #[test]
    fn test_fault_validate_requires_a_valid_substitute_status() {
        let missing = FaultConfig {
            kind: FaultKind::Status,
            probability: 1.0,
            seed: None,
            status: None,
            response: None,
            duration_ms: None,
        };
        let problem = missing.validate().expect("no status is invalid");
        assert!(problem.contains("`status` field"), "{}", problem);

        let out_of_range = FaultConfig {
            status: Some(700),
            ..missing
        };
        let problem = out_of_range.validate().expect("700 is invalid");
        assert!(problem.contains("100-599"), "{}", problem);
    }

    #[test]
    fn test_mock_config_deserializes_fault_at_both_levels() {
        let json = r#"{
            "method": "GET",
            "path": "/flaky",
            "status": 200,
            "response": {"ok": true},
            "fault": {"type": "connection_reset", "probability": 0.1},
            "sequence": [
                {"status": 200, "response": {"ok": true}, "fault": {"type": "truncated_body"}},
                {"status": 200, "response": {"ok": true}}
            ]
        }"#;
        let config: MockConfig = serde_json::from_str(json).unwrap();
        let fault = config.fault.expect("mock-level fault");
        assert_eq!(fault.kind, FaultKind::ConnectionReset);
        assert_eq!(fault.probability, 0.1);

        let steps = config.sequence.unwrap();
        let step_fault = steps[0].fault.as_ref().expect("step fault");
        assert_eq!(step_fault.kind, FaultKind::TruncatedBody);
        assert!(steps[1].fault.is_none(), "a step may stay faultless");
    }

    // ========================================================================
    // RequestRecord: the admin API's wire shape
    // ========================================================================

    /// A record as an older Mimic would have written it: none of the fields
    /// added for the mock inspector.
    const LEGACY_RECORD: &str = r#"{
        "id": 7,
        "timestamp": "2026-01-01T00:00:00Z",
        "method": "GET",
        "path": "/users",
        "query_params": {"page": "1"},
        "headers": {"accept": "application/json"},
        "body": null,
        "matched_mock": "GET:/users",
        "response_status": 200
    }"#;

    #[test]
    fn request_record_reads_a_log_written_before_the_new_fields() {
        let record: RequestRecord = serde_json::from_str(LEGACY_RECORD).unwrap();

        assert_eq!(record.id, 7);
        assert_eq!(record.path, "/users");
        // The pre-#108 shape — one value per key — still reads; it's wrapped
        // into the single-element list the current shape uses for that case.
        assert_eq!(
            record.query_params.get("page"),
            Some(&vec!["1".to_string()])
        );
        assert_eq!(record.matched_mock.as_deref(), Some("GET:/users"));
        // Everything new defaults to "nothing to report" rather than failing
        assert!(record.response_body.is_none());
        assert!(record.response_headers.is_empty());
        assert!(record.match_score.is_none());
        assert!(record.path_params.is_empty());
        assert!(record.match_explanation.is_none());
    }

    #[test]
    fn request_record_omits_empty_new_fields() {
        // An existing consumer of /admin/requests must not suddenly start
        // seeing a wall of nulls it has to skip past.
        let record = RequestRecord {
            id: 1,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            method: "GET".to_string(),
            path: "/users".to_string(),
            response_status: 200,
            ..Default::default()
        };

        let serialized = serde_json::to_string(&record).unwrap();
        for absent in [
            "response_body",
            "response_headers",
            "match_score",
            "path_params",
            "match_explanation",
        ] {
            assert!(
                !serialized.contains(absent),
                "{} should be omitted when empty: {}",
                absent,
                serialized
            );
        }
        // The fields that were always there stay unconditional
        assert!(serialized.contains("\"response_status\":200"));
    }

    #[test]
    fn request_record_serializes_the_new_fields_when_present() {
        let record = RequestRecord {
            id: 1,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            method: "GET".to_string(),
            path: "/users/42".to_string(),
            response_status: 200,
            response_body: Some(r#"{"id":42}"#.to_string()),
            response_headers: HashMap::from([(
                "content-type".to_string(),
                "application/json".to_string(),
            )]),
            match_score: Some(900),
            path_params: HashMap::from([("id".to_string(), "42".to_string())]),
            match_explanation: Some("matched mocks/get_user.json".to_string()),
            ..Default::default()
        };

        let round_tripped: RequestRecord =
            serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();

        assert_eq!(round_tripped.response_body, record.response_body);
        assert_eq!(round_tripped.match_score, Some(900));
        assert_eq!(
            round_tripped.path_params.get("id").map(String::as_str),
            Some("42")
        );
        assert_eq!(
            round_tripped.match_explanation.as_deref(),
            Some("matched mocks/get_user.json")
        );
    }

    #[test]
    fn mock_config_source_is_optional_and_omitted_when_unset() {
        let config: MockConfig =
            serde_json::from_str(r#"{"method":"GET","path":"/x","status":200,"response":{}}"#)
                .unwrap();
        assert!(config.source.is_none());
        assert!(!serde_json::to_string(&config).unwrap().contains("source"));
    }

    // ========================================================================
    // Scenario tags (#62)
    // ========================================================================

    fn tagged(tags: &[&str]) -> MockConfig {
        MockConfig {
            method: "GET".to_string(),
            path: "/x".to_string(),
            status: 200,
            response: serde_json::json!({}),
            consume_body: false,
            query_params: None,
            headers: None,
            body: None,
            delay_ms: None,
            response_headers: None,
            source: None,
            source_index: None,
            disabled: None,
            collection: None,
            sequence: None,
            tags: tags.iter().map(|t| t.to_string()).collect(),
            response_file: None,
            template: None,
            response_bytes: None,
            template_escape: None,
            fault: None,
        }
    }

    fn active(tags: &[&str]) -> HashSet<String> {
        tags.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn mock_config_without_tags_deserializes_to_an_empty_tag_list() {
        let config: MockConfig =
            serde_json::from_str(r#"{"method":"GET","path":"/x","status":200,"response":{}}"#)
                .unwrap();
        assert!(config.tags.is_empty());
        // Nothing new appears in the serialized form either, so a round trip
        // through Mimic doesn't rewrite an existing mock file's shape.
        assert!(!serde_json::to_string(&config).unwrap().contains("tags"));
    }

    #[test]
    fn mock_config_tags_round_trip() {
        let config: MockConfig = serde_json::from_str(
            r#"{"method":"POST","path":"/checkout","status":500,
                "response":{},"tags":["error-scenario","chaos"]}"#,
        )
        .unwrap();
        assert_eq!(config.tags, vec!["error-scenario", "chaos"]);
        assert!(serde_json::to_string(&config)
            .unwrap()
            .contains("error-scenario"));
    }

    #[test]
    fn untagged_mocks_are_active_with_and_without_a_filter() {
        let mock = tagged(&[]);
        assert!(mock.is_active(None));
        assert!(mock.is_active(Some(&active(&["happy-path"]))));
        assert!(mock.is_active(Some(&HashSet::new())));
    }

    #[test]
    fn tagged_mocks_need_one_active_tag() {
        let mock = tagged(&["error-scenario", "chaos"]);
        // No filter configured: tags are inert.
        assert!(mock.is_active(None));
        // One overlapping tag is enough.
        assert!(mock.is_active(Some(&active(&["chaos"]))));
        assert!(mock.is_active(Some(&active(&["chaos", "happy-path"]))));
        // Disjoint sets hide the mock.
        assert!(!mock.is_active(Some(&active(&["happy-path"]))));
        assert!(!mock.is_active(Some(&HashSet::new())));
    }

    #[test]
    fn tag_matching_is_case_sensitive() {
        let mock = tagged(&["Error-Scenario"]);
        assert!(!mock.is_active(Some(&active(&["error-scenario"]))));
        assert!(mock.is_active(Some(&active(&["Error-Scenario"]))));
    }

    #[test]
    fn parse_active_tags_splits_trims_and_drops_empties() {
        assert_eq!(
            parse_active_tags(Some("happy-path, smoke-test ,")),
            Some(active(&["happy-path", "smoke-test"]))
        );
        assert_eq!(
            parse_active_tags(vec!["a,b", "c"]),
            Some(active(&["a", "b", "c"]))
        );
    }

    #[test]
    fn parse_active_tags_treats_nothing_as_no_filter() {
        assert_eq!(parse_active_tags(None::<String>), None);
        assert_eq!(parse_active_tags(Some("")), None);
        assert_eq!(parse_active_tags(Some("   , ,")), None);
        assert_eq!(parse_active_tags(Vec::<String>::new()), None);
    }
}
