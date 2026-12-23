//! A small in-memory S3 endpoint for tests that run whole moves, renames and
//! deletes against it.

use super::config::MoveConfig;
use crate::test_s3::{serve, Fixture, Request, Response};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex},
    time::Duration,
};

/// Headers an object keeps besides its `x-amz-meta-*`.
const KEPT_HEADERS: [&str; 2] = ["content-type", "expires"];

#[derive(Clone, Debug)]
pub(crate) struct Object {
    pub(crate) body: Vec<u8>,
    pub(crate) headers: Vec<(String, String)>,
    /// Of the multipart upload it came from, 0 for any other object.
    parts: usize,
    /// Which write of the store it came from. Each takes a second.
    pub(crate) written: i64,
}

impl Object {
    fn etag(&self) -> String {
        match self.parts {
            0 => etag(&self.body),
            parts => etag(&self.body)
                .replacen('"', "", 1)
                .replace('"', &format!("-{parts}\"")),
        }
    }

    fn last_modified(&self) -> String {
        let time = chrono::DateTime::from_timestamp(1_700_000_000 + self.written, 0);
        time.unwrap()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string()
    }
}

/// Objects by `/bucket/key`.
type Objects = BTreeMap<String, Object>;
type BeforeRequest = Box<dyn Fn(&Request, &mut Objects) + Send + Sync>;
/// The HTTP status and error code of a request that is not carried out.
type Failure = fn(&Request) -> Option<(u16, &'static str)>;
type Matches = fn(&Request) -> bool;

#[derive(Default)]
pub(crate) struct Rules {
    /// An access key and a bucket that it may not read.
    pub(crate) unreadable: Option<(&'static str, &'static str)>,
    /// Whether DELETE checks If-Match: AWS does, R2 and MinIO ignore it.
    pub(crate) conditional_delete: bool,
    /// Whether CopyObject replaces its target whatever the conditions say, as
    /// MinIO does.
    pub(crate) overwriting_copies: bool,
    /// Whether CopyObject checks its target by R2's own headers only.
    pub(crate) r2_copies: bool,
    /// Whether the buckets keep versions.
    pub(crate) versioned: bool,
}

struct Upload {
    path: String,
    headers: Vec<(String, String)>,
    parts: BTreeMap<i32, Vec<u8>>,
}

#[derive(Default)]
struct State {
    before: Option<BeforeRequest>,
    failure: Option<Failure>,
    lost_reply: Option<Failure>,
    late: Option<(Matches, Option<Duration>)>,
    objects: Objects,
    uploads: BTreeMap<String, Upload>,
    started_uploads: usize,
    writes: i64,
}

pub(crate) struct TestStore {
    pub(crate) fixture: Fixture,
    state: Arc<Mutex<State>>,
}

impl TestStore {
    pub(crate) async fn start(rules: Rules) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let rules = Arc::new(rules);
        let fixture = serve({
            let state = state.clone();
            move |request| {
                let (state, rules) = (state.clone(), rules.clone());
                async move {
                    let (response, late) = {
                        let mut state = state.lock().unwrap();
                        let response = answer(&mut state, &rules, &request);
                        (response, state.late.filter(|(late, _)| late(&request)))
                    };
                    match late {
                        Some((_, Some(delay))) => tokio::time::sleep(delay).await,
                        Some((_, None)) => std::future::pending().await,
                        None => {}
                    }
                    response
                }
            }
        })
        .await;
        Self { fixture, state }
    }

    pub(crate) fn config(&self, bucket: &str, access_key: &str) -> MoveConfig {
        MoveConfig::Minio(crate::providers::minio::MinioConfig {
            bucket: bucket.into(),
            access_key_id: access_key.into(),
            secret_access_key: "secret".into(),
            endpoint_scheme: "http".into(),
            endpoint_host: self.fixture.endpoint.replace("http://", ""),
            force_path_style: true,
        })
    }

    pub(crate) fn put(&self, path: &str, body: &str) {
        let mut state = self.state.lock().unwrap();
        state.writes += 1;
        let object = Object {
            body: body.into(),
            headers: vec![
                ("content-type".into(), "text/plain".into()),
                ("expires".into(), "Thu, 01 Jan 2099 00:00:00 GMT".into()),
            ],
            parts: 0,
            written: state.writes,
        };
        state.objects.insert(path.into(), object);
    }

    pub(crate) fn get(&self, path: &str) -> Option<Object> {
        self.state.lock().unwrap().objects.get(path).cloned()
    }

    pub(crate) fn body(&self, path: &str) -> Option<String> {
        self.get(path)
            .map(|object| String::from_utf8(object.body).unwrap())
    }

    pub(crate) fn remove(&self, path: &str) {
        self.state.lock().unwrap().objects.remove(path);
    }

    /// Lets another client act right before each request that arrives from now on.
    pub(crate) fn before_requests(
        &self,
        act: impl Fn(&Request, &mut Objects) + Send + Sync + 'static,
    ) {
        self.state.lock().unwrap().before = Some(Box::new(act));
    }

    /// Which requests fail from now on.
    pub(crate) fn fail(&self, failure: Option<Failure>) {
        self.state.lock().unwrap().failure = failure;
    }

    /// Which requests are carried out from now on, but answered with an error.
    pub(crate) fn lose_replies(&self, lost_reply: Option<Failure>) {
        self.state.lock().unwrap().lost_reply = lost_reply;
    }

    /// Which requests are not answered at all from now on.
    pub(crate) fn keep_silent(&self, silent: Option<Matches>) {
        self.state.lock().unwrap().late = silent.map(|silent| (silent, None));
    }

    /// Which requests are answered only after this time from now on.
    pub(crate) fn answer_late(&self, late: Matches, delay: Duration) {
        self.state.lock().unwrap().late = Some((late, Some(delay)));
    }

    pub(crate) fn open_uploads(&self) -> usize {
        self.state.lock().unwrap().uploads.len()
    }

    /// `METHOD access-key` of every request for this path so far.
    pub(crate) fn requests(&self, path: &str) -> Vec<String> {
        let requests = self.fixture.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.path.split('?').next() == Some(path))
            .map(|request| format!("{} {}", request.method, access_key(request)))
            .collect()
    }
}

fn etag(body: &[u8]) -> String {
    let mut hash = DefaultHasher::new();
    body.hash(&mut hash);
    format!("\"{:016x}\"", hash.finish())
}

fn query(request: &Request, name: &str) -> Option<String> {
    let (_, query) = request.path.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| urlencoding::decode(value).unwrap().into_owned())
    })
}

/// From the signature: in a header, or in the query of a presigned URL.
fn access_key(request: &Request) -> String {
    let signed = request
        .headers
        .get("authorization")
        .and_then(|value| value.split_once("Credential="))
        .map(|(_, credential)| credential.to_string())
        .or_else(|| query(request, "X-Amz-Credential"))
        .unwrap_or_default();
    signed.split('/').next().unwrap_or_default().to_string()
}

fn range(value: Option<&String>) -> Option<std::ops::RangeInclusive<usize>> {
    let (start, end) = value?.strip_prefix("bytes=")?.split_once('-')?;
    Some(start.parse().ok()?..=end.parse().ok()?)
}

/// The body of a request, without the framing the SDK adds to a streamed one.
fn payload(request: &Request) -> Vec<u8> {
    let framed = request
        .headers
        .get("x-amz-content-sha256")
        .is_some_and(|hash| hash.starts_with("STREAMING-"));
    if !framed {
        return request.body.clone();
    }
    let mut rest = request.body.as_slice();
    let mut body = Vec::new();
    loop {
        // `size;chunk-signature=…`, a line break, the bytes, a line break.
        let end = rest.windows(2).position(|pair| pair == b"\r\n").unwrap();
        let line = std::str::from_utf8(&rest[..end]).unwrap();
        let size = usize::from_str_radix(line.split(';').next().unwrap(), 16).unwrap();
        if size == 0 {
            return body;
        }
        let start = end + 2;
        body.extend_from_slice(&rest[start..start + size]);
        rest = &rest[start + size + 2..];
    }
}

fn error(status: u16, code: &str) -> Response {
    Response::xml(
        status,
        &format!("<Error><Code>{code}</Code><Message>{code}</Message></Error>"),
    )
}

/// ListObjectsV2 of `/bucket`, always in one page.
fn list(objects: &Objects, bucket: &str, request: &Request) -> Response {
    let prefix = query(request, "prefix").unwrap_or_default();
    let delimiter = query(request, "delimiter").filter(|delimiter| !delimiter.is_empty());
    let mut folders = BTreeSet::new();
    let mut found = String::new();
    for (path, object) in objects {
        let key = path
            .strip_prefix(bucket)
            .and_then(|key| key.strip_prefix('/'));
        let Some(rest) = key.and_then(|key| key.strip_prefix(&prefix)) else {
            continue;
        };
        if let Some((folder, _)) = delimiter.as_ref().and_then(|d| rest.split_once(d)) {
            folders.insert(folder);
            continue;
        }
        found += &format!(
            "<Contents><Key>{prefix}{rest}</Key><Size>{}</Size><ETag>{}</ETag><LastModified>2026-01-01T00:00:00Z</LastModified></Contents>",
            object.body.len(),
            object.etag()
        );
    }
    for folder in folders {
        found += &format!("<CommonPrefixes><Prefix>{prefix}{folder}/</Prefix></CommonPrefixes>");
    }
    Response::xml(
        200,
        &format!("<ListBucketResult><IsTruncated>false</IsTruncated>{found}</ListBucketResult>"),
    )
}

fn answer(state: &mut State, rules: &Rules, request: &Request) -> Response {
    if let Some(before) = &state.before {
        before(request, &mut state.objects);
    }
    if let Some((status, code)) = state.failure.and_then(|failure| failure(request)) {
        return error(status, code);
    }
    let response = carry_out(state, rules, request);
    match state.lost_reply.and_then(|lost_reply| lost_reply(request)) {
        Some((status, code)) => error(status, code),
        None => response,
    }
}

fn carry_out(state: &mut State, rules: &Rules, request: &Request) -> Response {
    let path = request.path.split('?').next().unwrap().to_string();
    let header = |name: &str| request.headers.get(name);
    let kept = || -> Vec<(String, String)> {
        request
            .headers
            .iter()
            .filter(|(name, _)| {
                name.starts_with("x-amz-meta-") || KEPT_HEADERS.contains(&name.as_str())
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    };
    let may_read = |path: &str| {
        !rules.unreadable.is_some_and(|(key, bucket)| {
            key == access_key(request) && path.starts_with(&format!("/{bucket}/"))
        })
    };
    let current = state.objects.get(&path).map(Object::etag);
    // The conditions of a write, checked against what is at its key.
    let own_headers = rules.r2_copies && header("x-amz-copy-source").is_some();
    let prefix = if own_headers {
        "cf-copy-destination-"
    } else {
        ""
    };
    let condition = |name: &str| header(&format!("{prefix}{name}"));
    let refused = (condition("if-none-match").is_some() && current.is_some())
        || condition("if-match").is_some_and(|wanted| Some(wanted) != current.as_ref());
    if query(request, "list-type").is_some() {
        return list(&state.objects, path.trim_end_matches('/'), request);
    }
    let with_version = |response: Response, etag: &str| match rules.versioned {
        true => response.header("x-amz-version-id", etag.trim_matches('"')),
        false => response,
    };
    let upload_id = query(request, "uploadId");
    match (request.method.as_str(), upload_id) {
        ("HEAD" | "GET", None) => {
            if !may_read(&path) {
                return error(403, "AccessDenied");
            }
            let Some(object) = state.objects.get(&path) else {
                return error(404, "NoSuchKey");
            };
            let mut headers = object.headers.clone();
            headers.push(("etag".into(), object.etag()));
            headers.push(("last-modified".into(), object.last_modified()));
            let (status, body) = match range(header("range")) {
                Some(range) => {
                    let (start, end) = range.clone().into_inner();
                    let content_range = format!("bytes {start}-{end}/{}", object.body.len());
                    headers.push(("content-range".into(), content_range));
                    (206, object.body[range].to_vec())
                }
                None => (200, object.body.clone()),
            };
            headers.push(("content-length".into(), body.len().to_string()));
            let response = Response {
                status,
                headers,
                body,
            };
            with_version(response, &object.etag())
        }
        ("GET", Some(id)) => {
            let Some(upload) = state.uploads.get(&id) else {
                return error(404, "NoSuchUpload");
            };
            let parts: String = upload
                .parts
                .iter()
                .map(|(number, body)| {
                    format!(
                        "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag><Size>{}</Size></Part>",
                        etag(body),
                        body.len()
                    )
                })
                .collect();
            Response::xml(
                200,
                &format!(
                    "<ListPartsResult><IsTruncated>false</IsTruncated>{parts}</ListPartsResult>"
                ),
            )
        }
        ("PUT", upload_id) => {
            let copied = header("x-amz-copy-source");
            let body = if let Some(source) = copied {
                let source = source.split('?').next().unwrap();
                let source = format!("/{}", urlencoding::decode(source).unwrap());
                if !may_read(&source) {
                    return error(403, "AccessDenied");
                }
                let Some(object) = state.objects.get(&source) else {
                    return error(404, "NoSuchKey");
                };
                if header("x-amz-copy-source-if-match")
                    .is_some_and(|wanted| *wanted != object.etag())
                {
                    return error(412, "PreconditionFailed");
                }
                match range(header("x-amz-copy-source-range")) {
                    Some(range) => object.body[range].to_vec(),
                    None => object.body.clone(),
                }
            } else {
                payload(request)
            };
            let written = etag(&body);
            let result = if upload_id.is_some() {
                "CopyPartResult"
            } else {
                "CopyObjectResult"
            };
            if let Some(id) = upload_id {
                let Some(upload) = state.uploads.get_mut(&id) else {
                    return error(404, "NoSuchUpload");
                };
                let number = query(request, "partNumber").unwrap().parse().unwrap();
                upload.parts.insert(number, body);
            } else if refused && !(copied.is_some() && rules.overwriting_copies) {
                return error(412, "PreconditionFailed");
            } else {
                state.writes += 1;
                let object = Object {
                    body,
                    headers: kept(),
                    parts: 0,
                    written: state.writes,
                };
                state.objects.insert(path, object);
            }
            let response = match copied {
                Some(_) => {
                    Response::xml(200, &format!("<{result}><ETag>{written}</ETag></{result}>"))
                }
                None => Response::empty(200).header("etag", &written),
            };
            with_version(response, &written)
        }
        ("POST", None) => {
            state.started_uploads += 1;
            let id = format!("upload-{}", state.started_uploads);
            let upload = Upload {
                path,
                headers: kept(),
                parts: BTreeMap::new(),
            };
            state.uploads.insert(id.clone(), upload);
            Response::xml(
                200,
                &format!("<InitiateMultipartUploadResult><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"),
            )
        }
        ("POST", Some(id)) => {
            if refused {
                return error(412, "PreconditionFailed");
            }
            let Some(upload) = state.uploads.remove(&id) else {
                return error(404, "NoSuchUpload");
            };
            state.writes += 1;
            let object = Object {
                parts: upload.parts.len(),
                body: upload.parts.into_values().flatten().collect(),
                headers: upload.headers,
                written: state.writes,
            };
            let written = object.etag();
            state.objects.insert(upload.path, object);
            let response = Response::xml(
                200,
                &format!("<CompleteMultipartUploadResult><ETag>{written}</ETag></CompleteMultipartUploadResult>"),
            );
            with_version(response, &written)
        }
        ("DELETE", Some(id)) => {
            state.uploads.remove(&id);
            Response::empty(204)
        }
        ("DELETE", None) => {
            if rules.conditional_delete && refused {
                return error(412, "PreconditionFailed");
            }
            if query(request, "versionId").is_some() {
                // This is for good and brings back the version before it.
                if let Some(object) = state.objects.get_mut(&path) {
                    object.body = b"the version before".to_vec();
                }
            } else {
                state.objects.remove(&path);
            }
            Response::empty(204)
        }
        _ => error(405, "MethodNotAllowed"),
    }
}
