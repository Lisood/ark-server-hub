//! Direct, create-only uploads and optional, prefix-scoped recovery from general-purpose S3
//! buckets. No overwrites or object deletes. Bound memory independently of world size.
use super::{Control, Secrets, Settings};
use crate::secure::to_hex;
use quick_xml::{events::Event, Reader};
use ring::{digest, hmac};
use std::fmt::Write;
use std::io::{self, Read};
use std::time::Duration;
use ureq::{http, Agent, SendBody};

const MIB: u64 = 1024 * 1024;
const BAD_RESPONSE: &str = "S3 did not confirm the upload. Check the bucket before trying again.";
const UNCONFIRMED: &str = "S3 may have saved the backup but did not confirm it. Check the bucket before trying again.";
const CONFLICT: &str = "S3 reported a conflicting or existing object. Check the bucket before trying again.";

/// A file sent in one request, whose answer was lost. Its name is the job's own and is never overwritten, so sending it
/// again is safe.
const UNANSWERED: &str = "S3 didn't confirm the upload, so the backup may or may not be there.";

pub(super) fn may_be_saved(error: &str) -> bool {
    error.starts_with(UNANSWERED) || check_bucket(error)
}

pub(super) fn check_bucket(error: &str) -> bool {
    error.starts_with(UNCONFIRMED) || error.starts_with(CONFLICT)
}
pub(super) const READ_FAILED: &str = "The backup could not be read completely. Check the local copy.";
pub(super) const LEFTOVER: &str = "S3 could not confirm cleanup. Check the bucket for unfinished uploads.";
const BAD_ENDPOINT: &str = "Enter an HTTPS origin such as https://storage.example.com:9000, without a path or credentials.";

fn dns_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn origin(settings: &Settings) -> Result<String, String> {
    let region = settings.region.as_str();
    if !dns_name(region) || region.contains('.') || region != region.to_ascii_lowercase() {
        return Err("Enter the signing region, for example us-east-1 or auto.".into());
    }
    let bucket = settings.remote.as_str();
    if !(3..=63).contains(&bucket.len())
        || !dns_name(bucket)
        || bucket != bucket.to_ascii_lowercase()
        || bucket.parse::<std::net::Ipv4Addr>().is_ok()
    {
        return Err("Enter a 3–63 character bucket name using lowercase letters, numbers, hyphens or dots. Put folders in Prefix.".into());
    }
    if settings.endpoint.is_empty() {
        let suffix = if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        };
        return Ok(format!("s3.{region}.{suffix}"));
    }
    let raw = settings.endpoint.strip_prefix("https://").ok_or(BAD_ENDPOINT)?;
    let raw = raw.strip_suffix('/').unwrap_or(raw);
    let authority = raw.parse::<http::uri::Authority>().map_err(|_| BAD_ENDPOINT)?;
    let host = authority.host();
    let ipv6 = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .is_some_and(|s| s.parse::<std::net::Ipv6Addr>().is_ok());
    if !ipv6 && !dns_name(host) {
        return Err(BAD_ENDPOINT.into());
    }
    let port = authority.port_u16();
    let canonical = match port {
        Some(0) => return Err(BAD_ENDPOINT.into()),
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    if canonical != raw {
        return Err(BAD_ENDPOINT.into());
    }
    Ok(canonical.to_ascii_lowercase())
}

pub(super) fn validate(settings: &Settings) -> Result<(), String> {
    origin(settings).map(|_| ())
}

fn encoded(value: &str) -> String {
    let mut result = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            result.push(char::from(byte));
        } else {
            let _ = write!(result, "%{byte:02X}");
        }
    }
    result
}

fn sha(bytes: &[u8]) -> String {
    to_hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

fn sign(key: &[u8], message: &str) -> hmac::Tag {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), message.as_bytes())
}

struct Target<'a> {
    host: String,
    path: String,
    region: &'a str,
    secrets: &'a Secrets,
    agent: Agent,
    kib_per_second: u32,
    #[cfg(test)]
    loopback: bool,
}

type Response = http::Response<ureq::Body>;

struct Failure {
    message: String,
    transient: bool,
    /// The name is in use already.
    taken: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            transient: false,
            taken: false,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::from(message.to_string())
    }
}

fn transport_failed(error: ureq::Error, publishing: bool) -> Failure {
    // Nothing was sent, so nothing can have been saved.
    let unsent = match &error {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect) => true,
        ureq::Error::Io(e) => e.kind() == io::ErrorKind::ConnectionRefused,
        _ => false,
    };
    if publishing && !unsent {
        return UNCONFIRMED.into();
    }
    let transient = match &error {
        ureq::Error::ConnectionFailed | ureq::Error::Timeout(_) => true,
        ureq::Error::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::TimedOut
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    };
    Failure {
        message: format!("S3 request failed: {}.", crate::net::plain_error(&error)),
        transient,
        taken: false,
    }
}

impl<'a> Target<'a> {
    fn new(settings: &'a Settings, secrets: &'a Secrets, key: &str) -> Result<Self, String> {
        if key.len() > 1024 || key.split('/').any(|p| matches!(p, "" | "." | "..")) {
            return Err("The backup object name is invalid or too long.".into());
        }
        let mut target = Self::bucket(settings, secrets)?;
        if !target.path.ends_with('/') {
            target.path.push('/');
        }
        target.path.push_str(&key.split('/').map(encoded).collect::<Vec<_>>().join("/"));
        Ok(target)
    }

    fn bucket(settings: &'a Settings, secrets: &'a Secrets) -> Result<Self, String> {
        let mut host = origin(settings)?;
        if secrets.access_key.is_empty()
            || secrets.access_key.len() > 256
            || !secrets.access_key.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || secrets.secret_key.is_empty()
            || secrets.secret_key.len() > 4096
        {
            return Err("Check the S3 access key ID and secret key.".into());
        }
        // A dotted bucket won't match the TLS wildcard on an AWS virtual-host name.
        let path = if settings.endpoint.is_empty() && !settings.remote.contains('.') {
            host = format!("{}.{host}", settings.remote);
            "/".to_string()
        } else {
            format!("/{}", settings.remote)
        };
        let agent = Agent::config_builder()
            .tls_config(crate::net::platform_tls())
            .https_only(true)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_resolve(Some(Duration::from_secs(15)))
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(120)))
            .timeout_send_request(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(90)))
            .timeout_recv_body(Some(Duration::from_secs(180)))
            .build()
            .into();
        Ok(Self {
            host,
            path,
            region: &settings.region,
            secrets,
            agent,
            kib_per_second: settings.kib_per_second,
            #[cfg(test)]
            loopback: false,
        })
    }

    // https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html
    // The encoded path and sorted query are used verbatim on the wire as well as in the signature.
    fn authorization(&self, method: &str, query: &str, hash: &str, timestamp: &str, create: bool) -> String {
        let day = &timestamp[..8];
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let (condition, extra) = if create {
            ("if-none-match:*\n", "if-none-match;")
        } else {
            ("", "")
        };
        let signed = format!("host;{extra}x-amz-content-sha256;x-amz-date");
        let canonical = format!(
            "{method}\n{}\n{query}\nhost:{}\n{condition}x-amz-content-sha256:{hash}\nx-amz-date:{timestamp}\n\n{signed}\n{hash}",
            self.path, self.host
        );
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}", sha(canonical.as_bytes()));
        let signing_secret = zeroize::Zeroizing::new(format!("AWS4{}", self.secrets.secret_key));
        let date_key = sign(signing_secret.as_bytes(), day);
        let regional = sign(date_key.as_ref(), self.region);
        let service = sign(regional.as_ref(), "s3");
        let signing_key = sign(service.as_ref(), "aws4_request");
        let signature = to_hex(sign(signing_key.as_ref(), &string_to_sign).as_ref());
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
            self.secrets.access_key
        )
    }

    fn signed(&self, method: &str, query: &str, data: &[u8], create: bool) -> Result<http::request::Builder, String> {
        let hash = sha(data);
        let timestamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let auth = self.authorization(method, query, &hash, &timestamp, create);
        let mut header = http::HeaderValue::from_str(&auth).map_err(|_| "Check the S3 credentials.")?;
        header.set_sensitive(true);
        let mut url = format!("https://{}{}", self.host, self.path);
        #[cfg(test)]
        if self.loopback {
            assert!(self.host.parse::<std::net::SocketAddr>().unwrap().ip().is_loopback());
            url = format!("http://{}{}", self.host, self.path);
        }
        if !query.is_empty() {
            url.push('?');
            url.push_str(query);
        }
        let mut request = http::Request::builder()
            .method(method)
            .uri(url)
            .header("host", &self.host)
            .header("authorization", header)
            .header("x-amz-date", timestamp)
            .header("x-amz-content-sha256", hash);
        if create {
            request = request.header("if-none-match", "*");
        }
        if method == "PUT" || method == "POST" {
            request = request.header("content-length", data.len());
        }
        if method == "POST" && create {
            request = request.header("content-type", "application/xml");
        }
        Ok(request)
    }

    fn request(&self, method: &str, query: &str, data: &[u8], pace: Option<&Control>, create: bool) -> Result<Response, String> {
        self.attempt(method, query, data, pace, create).map_err(|e| e.message)
    }

    fn attempt(&self, method: &str, query: &str, data: &[u8], pace: Option<&Control>, create: bool) -> Result<Response, Failure> {
        let request = self.signed(method, query, data, create)?;
        let response = if data.is_empty() {
            self.agent.run(request.body(()).map_err(|_| BAD_ENDPOINT)?)
        } else {
            let mut reader = Paced {
                data,
                pace,
                metadata: method == "POST",
                kib_per_second: self.kib_per_second,
            };
            let request = request.body(SendBody::from_reader(&mut reader)).map_err(|_| BAD_ENDPOINT)?;
            let budget = if pace.is_some() {
                // A high or disabled cap is no guarantee of a fast uplink.
                let rate = if self.kib_per_second == 0 {
                    32
                } else {
                    self.kib_per_second.min(32)
                };
                let minimum = super::pacing::budget(data.len() as u64, rate);
                minimum + minimum / 5 // Allow for scheduler and socket overhead on long, slow transfers.
            } else {
                Duration::ZERO
            };
            let request = self
                .agent
                .configure_request(request)
                .timeout_send_body(Some(budget + Duration::from_secs(120)))
                .timeout_global(Some(budget + Duration::from_secs(360)))
                .build();
            self.agent.run(request)
        }
        .map_err(|e| transport_failed(e, create))?;
        match response.status().as_u16() {
            200 if method != "DELETE" => Ok(response),
            204 if method == "DELETE" => Ok(response),
            301..=399 => Err("S3 requested a redirect. Check the region and endpoint.".into()),
            401 | 403 => Err("S3 denied access. Check the keys, bucket permissions, region and computer clock.".into()),
            404 => Err("S3 could not find the bucket or upload. Check its name and region.".into()),
            code @ (409 | 412) => Err(Failure {
                message: CONFLICT.into(),
                transient: false,
                taken: code == 412,
            }),
            200..=299 | 408 | 500..=599 if create => Err(UNCONFIRMED.into()),
            code => Err(Failure {
                message: format!("S3 did not confirm the request (HTTP {code}). Check the destination."),
                transient: matches!(code, 408 | 429 | 500 | 502 | 503 | 504),
                taken: false,
            }),
        }
    }
}

// Feed ureq in small increments. Limiting disk reads into the staging buffer alone would
// otherwise turn each multi-megabyte part into a burst on the game server's uplink.
struct Paced<'a> {
    data: &'a [u8],
    pace: Option<&'a Control>,
    metadata: bool,
    kib_per_second: u32,
}

impl Read for Paced<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        // At 1 KiB/s a fixed 64 KiB block would leave the connection idle for over
        // a minute before the first write. Keep each pacing interval at most 250 ms.
        let chunk = match self.kib_per_second {
            1..=255 => self.kib_per_second as usize * 256,
            _ => 64 * 1024,
        };
        let n = out.len().min(self.data.len()).min(chunk);
        if n > 0 {
            if let Some(control) = self.pace {
                let result = if self.metadata { control.pace_metadata(n) } else { control.pace(n) };
                result.map_err(io::Error::other)?;
            }
            out[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
        }
        Ok(n)
    }
}

// CompleteMultipartUpload may start with HTTP 200, send whitespace and then return
// an Error document. Require the named success root and its direct child through EOF.
fn field(xml: &str, expected: &[u8], wanted: &[u8]) -> Result<String, String> {
    let xml = xml.trim();
    let mut reader = Reader::from_str(xml);
    let mut result = None;
    let mut depth = 0;
    let mut done = false;
    loop {
        match reader.read_event().map_err(|_| BAD_RESPONSE)? {
            Event::Start(tag) => {
                let name = tag.local_name();
                if done || (depth == 0 && name.as_ref() != expected) || (depth > 0 && name.as_ref() == b"Error") || depth > 16 {
                    return Err(BAD_RESPONSE.into());
                }
                if depth == 1 && name.as_ref() == wanted {
                    let span = reader.read_to_end(tag.name()).map_err(|_| BAD_RESPONSE)?;
                    let raw = xml.get(span.start as usize..span.end as usize).ok_or(BAD_RESPONSE)?;
                    if result.is_some() || raw.contains('<') || raw.is_empty() || raw.len() > 4096 {
                        return Err(BAD_RESPONSE.into());
                    }
                    result = Some(quick_xml::escape::unescape(raw).map_err(|_| BAD_RESPONSE)?.into_owned());
                } else {
                    depth += 1;
                }
            }
            Event::End(_) if depth > 0 => {
                depth -= 1;
                done = depth == 0;
            }
            Event::Empty(tag) if depth > 0 && tag.local_name().as_ref() != b"Error" => {}
            Event::Text(text) if depth > 0 || text.iter().all(u8::is_ascii_whitespace) => {}
            Event::Decl(_) if !done && depth == 0 => {}
            Event::GeneralRef(_) | Event::CData(_) if depth > 0 => {}
            Event::Eof if done => return result.ok_or_else(|| BAD_RESPONSE.into()),
            _ => return Err(BAD_RESPONSE.into()),
        }
    }
}

fn xml_field(mut response: Response, root: &[u8], tag: &[u8]) -> Result<String, String> {
    let xml = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .map_err(|_| BAD_RESPONSE)?;
    field(&xml, root, tag)
}

// A definite Error document means the multipart upload can be aborted. A broken
// connection, truncated document or missing success field leaves its fate unknown.
fn completed(mut response: Response) -> Result<(), String> {
    let xml = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .map_err(|_| UNCONFIRMED)?;
    if field(&xml, b"Error", b"Code").is_ok() {
        return Err(BAD_RESPONSE.into());
    }
    field(&xml, b"CompleteMultipartUploadResult", b"ETag")
        .map(|_| ())
        .map_err(|_| UNCONFIRMED.into())
}

fn etag(response: &Response) -> Result<&str, String> {
    response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .filter(|tag| !tag.is_empty() && tag.len() <= 256)
        .ok_or_else(|| BAD_RESPONSE.into())
}

fn length(response: &Response) -> Option<u64> {
    let length = response.headers().get("content-length")?;
    length.to_str().ok()?.parse().ok()
}

fn part_size(size: u64) -> Result<u64, String> {
    // S3 accepts up to 10,000 parts. Round up in MiB and bound staging memory.
    let bytes = size.div_ceil(10_000).div_ceil(MIB).max(8) * MIB;
    if bytes > 64 * MIB {
        return Err("This backup exceeds the 625 GiB limit for S3 uploads.".into());
    }
    Ok(bytes)
}

fn check(control: &Control) -> Result<(), String> {
    control.checkpoint().map_err(|_| "The upload was interrupted.".into())
}

fn read_part(reader: &mut dyn Read, buffer: &mut [u8], last: bool, control: &Control) -> Result<(), String> {
    for chunk in buffer.chunks_mut(64 * 1024) {
        check(control)?;
        reader.read_exact(chunk).map_err(|_| READ_FAILED)?;
    }
    if last && reader.read(&mut [0]).map_err(|_| READ_FAILED)? != 0 {
        return Err(READ_FAILED.into());
    }
    check(control)
}

pub(super) fn upload(
    settings: &Settings,
    secrets: &Secrets,
    key: &str,
    size: u64,
    reader: &mut dyn Read,
    control: &Control,
) -> Result<(), String> {
    let target = Target::new(settings, secrets, key)?;
    send_backup(&target, size, reader, control)
}

fn send_backup(target: &Target<'_>, size: u64, reader: &mut dyn Read, control: &Control) -> Result<(), String> {
    let limit = part_size(size)?.min(size);
    let mut buffer = vec![0; limit as usize];
    read_part(reader, &mut buffer, size == limit, control)?;
    if size == limit {
        let mut taken = false;
        let sent = control.request(|| {
            target.attempt("PUT", "", &buffer, Some(control), true).map_err(|failure| {
                taken = failure.taken;
                failure.message
            })
        });
        // The name holds this job's random id, so what is there already is this file, from a try whose answer was lost.
        if taken {
            let there = target.request("HEAD", "", &[], None, false).map_err(|_| UNANSWERED)?;
            return (length(&there) == Some(size)).then_some(()).ok_or_else(|| CONFLICT.into());
        }
        let confirmed = sent.and_then(|response| etag(&response).map(drop).map_err(|_| UNCONFIRMED.into()));
        return confirmed.map_err(|why| if why == UNCONFIRMED { UNANSWERED.into() } else { why });
    }
    let created = target.request("POST", "uploads=", &[], None, false)?;
    let id = xml_field(created, b"InitiateMultipartUploadResult", b"UploadId")?;
    let query = format!("uploadId={}", encoded(&id));
    let mut send = || -> Result<(), String> {
        let mut manifest = String::from("<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
        let mut remaining = size;
        for index in 1..=size.div_ceil(limit) {
            let bytes = remaining.min(limit);
            let part = &mut buffer[..bytes as usize];
            if index > 1 {
                read_part(reader, part, bytes == remaining, control)?;
            }
            check(control)?;
            let numbered = format!("partNumber={index}&{query}");
            let response = control.retry_part(|| {
                target
                    .attempt("PUT", &numbered, part, Some(control), false)
                    .map_err(|e| (e.message, e.transient))
            })?;
            let tag = quick_xml::escape::escape(etag(&response)?);
            let _ = write!(manifest, "<Part><PartNumber>{index}</PartNumber><ETag>{tag}</ETag></Part>");
            remaining -= bytes;
        }
        manifest.push_str("</CompleteMultipartUpload>");
        check(control)?;
        let reply = control.request(|| target.request("POST", &query, manifest.as_bytes(), Some(control), true))?;
        completed(reply)
    };
    if let Err(error) = send() {
        if error == UNCONFIRMED {
            return Err(error);
        }
        // Only abort a known failed upload. Lifecycle expiry covers abrupt exit.
        if target.request("DELETE", &query, &[], None, false).is_err() {
            return Err(format!("{error} {LEFTOVER}"));
        }
        return Err(error);
    }
    Ok(())
}

pub(super) fn probe(settings: &Settings, secrets: &Secrets, key: &str, control: &Control) -> Result<(), String> {
    let target = Target::new(settings, secrets, key)?;
    probe_target(&target, control)
}

const MARKER: &[u8] = b"ARK Server Hub connection check\n";

fn probe_target(target: &Target<'_>, control: &Control) -> Result<(), String> {
    check(control)?;
    control.total(MARKER.len() as u64);
    let put = control.request(|| target.request("PUT", "", MARKER, Some(control), true))?;
    let head = target
        .request("HEAD", "", &[], None, false)
        .map_err(|e| format!("The test file was written but could not be verified. Check read permission. {e}"))?;
    if length(&head) != Some(MARKER.len() as u64) || etag(&head)? != etag(&put)? {
        return Err("S3 returned different details for the test file. Check the bucket.".into());
    }
    Ok(())
}

// ListObjectsV2 can return an error or malformed XML with HTTP 200. Parse only direct
// result/Contents fields and never turn response text into GUI errors or logs.
const BAD_LIST: &str = "S3 returned an invalid backup list. Check the destination and try again.";
const BAD_DOWNLOAD: &str = "The remote backup changed or the download was incomplete. Refresh the list and try again.";
const INTERRUPTED_DOWNLOAD: &str = "The download stopped before the connection finished. Check the connection and retry.";
pub(super) type Page = (Vec<(String, u64)>, Option<String>);

fn prefix(settings: &Settings) -> String {
    if settings.prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", settings.prefix)
    }
}

fn valid_key(key: &str, prefix: &str) -> bool {
    key.len() <= 1024 && key.starts_with(prefix) && !key.contains('\\') && key.split('/').all(crate::paths::valid_transfer_component)
}

fn page(xml: &str, prefix: &str) -> Result<Page, String> {
    let xml = xml.trim();
    let mut reader = Reader::from_str(xml);
    let mut rows = Vec::new();
    let mut truncated = None;
    let mut token = None;
    let mut depth = 0;
    let mut done = false;
    let mut entries = 0;
    let mut in_entry = false;
    let mut key = None;
    let mut size = None;
    loop {
        match reader.read_event().map_err(|_| BAD_LIST)? {
            Event::Start(tag) => {
                let name = tag.local_name();
                let name = name.as_ref();
                if done || depth > 16 || (depth == 0 && name != b"ListBucketResult") || name == b"Error" {
                    return Err(BAD_LIST.into());
                }
                if depth == 1 && name == b"Contents" {
                    entries += 1;
                    if entries > 100 {
                        return Err(BAD_LIST.into());
                    }
                    in_entry = true;
                }
                if (depth == 1 && matches!(name, b"IsTruncated" | b"NextContinuationToken"))
                    || (depth == 2 && in_entry && matches!(name, b"Key" | b"Size"))
                {
                    let span = reader.read_to_end(tag.name()).map_err(|_| BAD_LIST)?;
                    let raw = xml.get(span.start as usize..span.end as usize).ok_or(BAD_LIST)?;
                    if raw.contains('<') || raw.len() > 16 * 1024 || raw.is_empty() {
                        return Err(BAD_LIST.into());
                    }
                    let value = quick_xml::escape::unescape(raw).map_err(|_| BAD_LIST)?;
                    match name {
                        b"Key" if key.is_none() => key = Some(value.into_owned()),
                        b"Size" if size.is_none() => size = Some(value.parse::<u64>().map_err(|_| BAD_LIST)?),
                        b"IsTruncated" if truncated.is_none() => truncated = Some(value.parse::<bool>().map_err(|_| BAD_LIST)?),
                        b"NextContinuationToken" if token.is_none() && value.len() <= 4096 => token = Some(value.into_owned()),
                        _ => return Err(BAD_LIST.into()),
                    }
                } else {
                    depth += 1;
                }
            }
            Event::End(_) if depth > 0 => {
                if depth == 2 && in_entry {
                    let key = key.take().ok_or(BAD_LIST)?;
                    let size = size.take().ok_or(BAD_LIST)?;
                    if valid_key(&key, prefix) {
                        rows.push((key, size));
                    }
                    in_entry = false;
                }
                depth -= 1;
                done = depth == 0;
            }
            Event::Empty(tag) if depth > 0 && !matches!(tag.local_name().as_ref(), b"Error" | b"Contents" | b"Key" | b"Size") => {}
            Event::Text(text) if depth > 0 || text.iter().all(u8::is_ascii_whitespace) => {}
            Event::Decl(_) if !done && depth == 0 => {}
            Event::GeneralRef(_) | Event::CData(_) if depth > 0 => {}
            Event::Eof if done && truncated == Some(token.is_some()) => return Ok((rows, token)),
            _ => return Err(BAD_LIST.into()),
        }
    }
}

// Keep one TLS connection pool for the entire scan, including continuation requests.
pub(super) fn listing<'a>(
    settings: &'a Settings,
    secrets: &'a Secrets,
) -> Result<impl Fn(Option<&str>) -> Result<Page, String> + 'a, String> {
    let target = Target::bucket(settings, secrets)?;
    let prefix = prefix(settings);
    Ok(move |continuation: Option<&str>| list_page(&target, &prefix, continuation))
}

fn list_page(target: &Target<'_>, prefix: &str, continuation: Option<&str>) -> Result<Page, String> {
    let mut query = String::new();
    if let Some(token) = continuation {
        if token.is_empty() || token.len() > 4096 {
            return Err(BAD_LIST.into());
        }
        query = format!("continuation-token={}&", encoded(token));
    }
    let _ = write!(query, "list-type=2&max-keys=100&prefix={}", encoded(prefix));
    let mut response = target.request("GET", &query, &[], None, false)?;
    let xml = response
        .body_mut()
        .with_config()
        .limit(512 * 1024)
        .read_to_string()
        .map_err(|_| BAD_LIST)?;
    let page = page(&xml, prefix)?;
    if continuation.is_some() && continuation == page.1.as_deref() {
        return Err(BAD_LIST.into());
    }
    Ok(page)
}

pub(super) fn download(settings: &Settings, secrets: &Secrets, key: &str, expected: u64, output: &mut dyn io::Write) -> Result<(), String> {
    if !valid_key(key, &prefix(settings)) {
        return Err("Choose a backup inside the configured S3 folder.".into());
    }
    let target = Target::new(settings, secrets, key)?;
    receive(&target, expected, output)
}

// Bound each GET's deadline even when downloading a large world through a throttled writer.
// Pin the first response's ETag on subsequent ranges so versions cannot be spliced together.
fn receive(target: &Target<'_>, expected: u64, output: &mut dyn io::Write) -> Result<(), String> {
    let chunk = match target.kib_per_second {
        0 => 8 * MIB,
        rate => (u64::from(rate) * 1024 * 15).clamp(128 * 1024, 8 * MIB),
    };
    let ranged = expected > chunk;
    let mut version: Option<String> = None;
    let mut start = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let bytes = (expected - start).min(chunk);
        let mut request = target.signed("GET", "", &[], false)?.header("accept-encoding", "identity");
        if ranged {
            request = request.header("range", format!("bytes={start}-{}", start + bytes - 1));
            if let Some(tag) = &version {
                request = request.header("if-match", tag);
            }
        }
        let wait = super::pacing::budget(bytes, target.kib_per_second);
        let request = target
            .agent
            .configure_request(request.body(()).map_err(|_| BAD_ENDPOINT)?)
            .timeout_recv_body(Some(wait + Duration::from_secs(120)))
            .timeout_global(Some(wait + Duration::from_secs(180)))
            .build();
        let mut response = target
            .agent
            .run(request)
            .map_err(|e| format!("S3 download failed: {}.", crate::net::plain_error(&e)))?;
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return Err("S3 denied read access. Check the bucket and object permissions.".into());
        }
        if status != if ranged { 206 } else { 200 } {
            return Err(BAD_DOWNLOAD.into());
        }
        let headers = response.headers();
        if headers.contains_key("content-encoding") && headers["content-encoding"] != "identity" {
            return Err(BAD_DOWNLOAD.into());
        }
        if let Some(len) = headers.get("content-length") {
            if len.to_str().ok().and_then(|s| s.parse::<u64>().ok()) != Some(bytes) {
                return Err(BAD_DOWNLOAD.into());
            }
        }
        if ranged {
            let expected_range = format!("bytes {start}-{}/{expected}", start + bytes - 1);
            let tag = etag(&response).map_err(|_| BAD_DOWNLOAD)?;
            if headers.get("content-range").and_then(|v| v.to_str().ok()) != Some(expected_range.as_str())
                || tag.starts_with("W/")
                || version.as_ref().is_some_and(|v| v != tag)
            {
                return Err(BAD_DOWNLOAD.into());
            }
            version = Some(tag.to_string());
        }
        let mut body = response.body_mut().as_reader();
        let mut left = bytes;
        while left > 0 {
            let n = left.min(buffer.len() as u64) as usize;
            let read = body.read(&mut buffer[..n]).map_err(|_| INTERRUPTED_DOWNLOAD)?;
            if read == 0 {
                return Err(INTERRUPTED_DOWNLOAD.into());
            }
            // The caller can signal cancellation as Interrupted. write_all would
            // swallow that signal and retry a cancelled job forever.
            let mut data = &buffer[..read];
            while !data.is_empty() {
                let n = output
                    .write(data)
                    .map_err(|e| format!("Could not write the downloaded backup ({}).", e.kind()))?;
                if n == 0 || n > data.len() {
                    return Err("Could not write the downloaded backup.".into());
                }
                data = &data[n..];
            }
            left -= read as u64;
        }
        if body.read(&mut [0]).map_err(|_| INTERRUPTED_DOWNLOAD)? != 0 {
            return Err(BAD_DOWNLOAD.into());
        }
        start += bytes;
        if start == expected {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            remote: "examplebucket".into(),
            region: "us-east-1".into(),
            endpoint: String::new(),
            ..Default::default()
        }
    }

    fn credentials() -> Secrets {
        // Public test values from AWS's GET Bucket Lifecycle example.
        Secrets {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            password: String::new(),
        }
    }

    #[test]
    fn signature_matches_aws_lifecycle_vector() {
        let settings = settings();
        let secrets = credentials();
        let mut target = Target::new(&settings, &secrets, "backup.zip").unwrap();
        target.host = "examplebucket.s3.amazonaws.com".into();
        target.path = "/".into();
        let auth = target.authorization("GET", "lifecycle=", &sha(b""), "20130524T000000Z", false);
        assert!(auth.ends_with("Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"));
        let write = target.authorization("PUT", "", &sha(b"data"), "20130524T000000Z", true);
        assert!(write.contains("SignedHeaders=host;if-none-match;x-amz-content-sha256;x-amz-date"));
    }

    #[test]
    fn rejects_confused_authorities_and_invalid_bucket_or_region() {
        let mut s = settings();
        for endpoint in [
            "http://storage.example",
            "https://user:password@storage.example",
            "https://storage.example:0",
            "https://storage.example:65536",
            "https://storage.example#fragment",
            "https://storage.example?token",
            "https://storage.example/bucket",
            "https://storage.example\\prefix",
            "https://storage.example//",
            "https://storage.example%2Fpath",
            "https://storage.example\r\nx:evil",
        ] {
            s.endpoint = endpoint.into();
            assert_eq!(validate(&s).unwrap_err(), BAD_ENDPOINT, "{endpoint:?}");
        }
        s.endpoint.clear();
        for bucket in [
            "ab",
            "192.0.2.1",
            "bucket..name",
            "a.-b",
            "some/key",
            "bkt:443",
            "AAA",
            "s3://bucket",
        ] {
            s.remote = bucket.into();
            assert!(validate(&s).is_err(), "{bucket}");
        }
        s.remote = "good-name".into();
        s.region = "us-east-1.example.org/".into();
        assert!(validate(&s).is_err());
    }

    #[test]
    fn signs_exact_origin_and_percent_encodes_untrusted_query_data() {
        let mut s = settings();
        let keys = credentials();
        assert_eq!(
            Target::new(&s, &keys, "a").unwrap().host,
            "examplebucket.s3.us-east-1.amazonaws.com"
        );
        s.remote = "my.bucket".into();
        assert_eq!(Target::new(&s, &keys, "a").unwrap().host, "s3.us-east-1.amazonaws.com");
        s.endpoint = "https://Minio.example:9000/".into();
        let target = Target::new(&s, &keys, "folder/one +two.zip").unwrap();
        assert_eq!(target.host, "minio.example:9000");
        assert_eq!(target.path, "/my.bucket/folder/one%20%2Btwo.zip");
        assert_eq!(encoded("abc&x=/+%="), "abc%26x%3D%2F%2B%25%3D");
        assert!(Target::new(&s, &keys, "foo/../backup").is_err());
    }

    #[test]
    fn completion_must_be_a_whole_success_document_even_on_http_200() {
        let parse = |xml: &str| field(xml, b"CompleteMultipartUploadResult", b"ETag");
        let result = parse(
            " \n<?xml version=\"1.0\"?><CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
            <Location>https://example.org</Location><ETag>&quot;hash-2&quot;</ETag></CompleteMultipartUploadResult>\n",
        )
        .unwrap();
        assert_eq!(result, "\"hash-2\"");
        for bad in [
            "<Error><Message>private storage error</Message></Error>",
            "<CompleteMultipartUploadResult><ETag>abc</ETag>",
            "<CompleteMultipartUploadResult><ETag>abc</ETag><Error/></CompleteMultipartUploadResult>",
            "<CompleteMultipartUploadResult><ETag>a</ETag><ETag>b</ETag></CompleteMultipartUploadResult>",
            "<CompleteMultipartUploadResult><ETag>abc</ETag></CompleteMultipartUploadResult><Error/>",
            "<CompleteMultipartUploadResult/>",
            "<!DOCTYPE x><CompleteMultipartUploadResult><ETag>abc</ETag></CompleteMultipartUploadResult>",
        ] {
            assert_eq!(parse(bad).unwrap_err(), BAD_RESPONSE);
        }
    }

    #[test]
    fn part_count_memory_and_feed_are_bounded() {
        assert_eq!(part_size(1).unwrap(), 8 * MIB);
        assert_eq!(part_size(80_000 * MIB + 1).unwrap(), 9 * MIB);
        assert_eq!(part_size(640_000 * MIB).unwrap(), 64 * MIB);
        assert!(part_size(640_000 * MIB + 1).is_err());
        assert!(part_size(u64::MAX).is_err());
        let data = vec![1; 65_537];
        let mut paced = Paced {
            data: &data,
            pace: None,
            metadata: false,
            kib_per_second: 0,
        };
        let mut out = vec![0; data.len()];
        assert_eq!(paced.read(&mut out).unwrap(), 65_536);
        assert_eq!(paced.read(&mut out[65_536..]).unwrap(), 1);
        assert_eq!(paced.read(&mut out).unwrap(), 0);
        assert_eq!(data, out);
        paced.data = &data;
        paced.kib_per_second = 1;
        assert_eq!(paced.read(&mut out).unwrap(), 256);
    }

    #[test]
    fn list_rejects_malformed_pages_and_filters_unsafe_keys() {
        let xml = "<ListBucketResult><IsTruncated>false</IsTruncated>\
            <Contents><Key>ark/ok &amp; fine.zip</Key><Size>200</Size></Contents>\
            <Contents><Key>ark-backups/other.zip</Key><Size>500</Size></Contents>\
            <Contents><Key>ark/../private</Key><Size>2</Size></Contents></ListBucketResult>";
        assert_eq!(page(xml, "ark/").unwrap(), (vec![("ark/ok & fine.zip".into(), 200)], None));
        for bad in [
            xml.replace("false", "true"),
            xml.replace("200", "-1"),
            xml.replace("<Size>200", "<Size>12</Size><Size>200"),
            xml.replace("</ListBucketResult>", ""),
            xml.replace("ark/ok", "<Error/>"),
            format!(
                "<ListBucketResult><IsTruncated>false</IsTruncated>{}</ListBucketResult>",
                "<Contents><Key>a</Key><Size>1</Size></Contents>".repeat(101)
            ),
        ] {
            assert_eq!(page(&bad, "ark/").unwrap_err(), BAD_LIST);
        }
        for key in [
            "../bad",
            "/path",
            "ark/.",
            "ark//file",
            "ark/a\\bad",
            "ark/x:y",
            "ark/NUL",
            "other/test",
        ] {
            assert!(!valid_key(key, "ark/"));
        }
    }

    // Each response closes its socket so a failed client request can't keep the fixture alive.
    fn get_fixture(script: Vec<(&'static str, String, Vec<u8>)>, run: impl FnOnce(&mut Target<'_>)) {
        get_fixture_with_shortfall(script, 0, run);
    }

    fn get_fixture_with_shortfall(script: Vec<(&'static str, String, Vec<u8>)>, shortfall: usize, run: impl FnOnce(&mut Target<'_>)) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            for (path, response, data) in script {
                let start = Instant::now();
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < Duration::from_secs(10) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("missing GET: {e}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut stream = BufReader::new(&mut socket);
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
                let mut headers = std::collections::HashMap::new();
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                }
                assert!(headers["authorization"].starts_with("AWS4-HMAC-SHA256 Credential="));
                if response.starts_with("206") {
                    if data.len() == 1 {
                        assert_eq!(headers["range"], "bytes=131072-131072");
                        assert_eq!(headers["if-match"], "\"v1\"");
                    } else {
                        assert_eq!(headers["range"], "bytes=0-131071");
                        assert!(!headers.contains_key("if-match"));
                    }
                }
                write!(
                    socket,
                    "HTTP/1.1 {response}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len() + shortfall
                )
                .unwrap();
                socket.write_all(&data).unwrap();
            }
        });
        let s = settings();
        let keys = credentials();
        let mut target = Target::bucket(&s, &keys).unwrap();
        target.host = address.to_string();
        target.loopback = true;
        target.agent = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        run(&mut target);
        server.join().unwrap();
    }

    #[test]
    fn signed_bucket_pages_escape_token_and_scope_prefix() {
        let first =
            b"<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>X+/=&amp;</NextContinuationToken></ListBucketResult>";
        let second = b"<ListBucketResult><Contents><Size>23</Size><Key>ark/a.zip</Key></Contents><IsTruncated>false</IsTruncated></ListBucketResult>";
        get_fixture(
            vec![
                ("/?list-type=2&max-keys=100&prefix=ark%2F", "200 OK".into(), first.to_vec()),
                (
                    "/?continuation-token=X%2B%2F%3D%26&list-type=2&max-keys=100&prefix=ark%2F",
                    "200 OK".into(),
                    second.to_vec(),
                ),
            ],
            |target| {
                let (rows, token) = list_page(target, "ark/", None).unwrap();
                assert!(rows.is_empty());
                assert_eq!(token.as_deref(), Some("X+/=&"));
                let next = list_page(target, "ark/", token.as_deref()).unwrap();
                assert_eq!(next, (vec![("ark/a.zip".into(), 23)], None));
            },
        );
    }

    #[test]
    fn connection_closing_before_the_announced_length_is_an_interrupted_download() {
        get_fixture_with_shortfall(vec![("/ark/a.zip", "200 OK".into(), b"abc".to_vec())], 1, |target| {
            target.path = "/ark/a.zip".into();
            assert_eq!(receive(target, 4, &mut Vec::new()).unwrap_err(), INTERRUPTED_DOWNLOAD);
        });
    }

    #[test]
    fn exact_download_detects_size_change_and_propagates_writer_failure() {
        get_fixture(vec![("/ark/a.zip", "200 OK".into(), b"abc".to_vec()); 4], |target| {
            target.path = "/ark/a.zip".into();
            let mut bytes = Vec::new();
            receive(target, 3, &mut bytes).unwrap();
            assert_eq!(bytes, b"abc");
            assert!(receive(target, 4, &mut bytes).is_err());
            assert!(receive(target, 2, &mut bytes).is_err());
            let mut short = &mut [0u8; 1][..];
            assert!(receive(target, 3, &mut short).unwrap_err().contains("write"));
        });
    }

    #[test]
    fn range_download_stops_before_writing_a_different_version() {
        for tag in ["v1", "v2"] {
            get_fixture(
                vec![
                    (
                        "/ark/a.zip",
                        "206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 0-131071/131073".into(),
                        vec![3; 131072],
                    ),
                    (
                        "/ark/a.zip",
                        format!("206 Partial Content\r\nETag: \"{tag}\"\r\nContent-Range: bytes 131072-131072/131073"),
                        vec![7],
                    ),
                ],
                |target| {
                    target.path = "/ark/a.zip".into();
                    target.kib_per_second = 1;
                    let mut bytes = Vec::new();
                    let result = receive(target, 131073, &mut bytes);
                    assert_eq!(result.is_ok(), tag == "v1");
                    assert_eq!(bytes.len(), 131072 + usize::from(tag == "v1"));
                },
            );
        }
    }

    #[derive(Copy, Clone, PartialEq)]
    enum Case {
        Multipart,
        EmbeddedError,
        RetryPart,
        RefusedPart,
        UnclearReply,
        UnavailableAtCommit,
        Conflict,
        Probe,
        MismatchedProbe,
    }

    // Real HTTP framing, signing, streamed request bodies and XML, without a provider account.
    fn fixture(case: Case) -> Result<(), String> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let probe = matches!(case, Case::Probe | Case::MismatchedProbe);
        let fail = case == Case::EmbeddedError;
        let server = std::thread::spawn(move || {
            let requests = [
                "POST /bucket/a.zip?uploads=",
                "PUT /bucket/a.zip?partNumber=1&uploadId=one%2B%2F%3D",
                "PUT /bucket/a.zip?partNumber=2&uploadId=one%2B%2F%3D",
                "POST /bucket/a.zip?uploadId=one%2B%2F%3D",
                "DELETE /bucket/a.zip?uploadId=one%2B%2F%3D",
            ];
            let steps = match case {
                Case::EmbeddedError | Case::Conflict => &[0, 1, 2, 3, 4][..],
                Case::RetryPart => &[0, 1, 2, 2, 3][..],
                Case::RefusedPart => &[0, 1, 4][..],
                Case::Probe | Case::MismatchedProbe => &[0, 1][..],
                _ => &[0, 1, 2, 3][..],
            };
            for (step, &i) in steps.iter().enumerate() {
                let expected = if probe {
                    ["PUT /bucket/a.zip", "HEAD /bucket/a.zip"][i]
                } else {
                    requests[i]
                };
                let start = Instant::now();
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < Duration::from_secs(10) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("missing request {expected}: {e}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut stream = BufReader::new(&mut socket);
                let mut first = String::new();
                stream.read_line(&mut first).unwrap();
                assert_eq!(first, format!("{expected} HTTP/1.1\r\n"));
                let mut headers = std::collections::HashMap::new();
                loop {
                    let mut line = String::new();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                    headers.insert(key.to_ascii_lowercase(), value.trim().to_string());
                }
                assert_eq!(headers["host"], address.to_string());
                assert!(headers["authorization"].starts_with("AWS4-HMAC-SHA256 Credential="));
                assert!(!headers["authorization"].contains(&credentials().secret_key));
                let create = i == if probe { 0 } else { 3 };
                assert_eq!(headers.get("if-none-match").map(String::as_str), create.then_some("*"));
                assert!(!headers.contains_key("transfer-encoding"));
                if headers.contains_key("expect") {
                    stream.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                }
                let len = headers.get("content-length").map_or(0, |s| s.parse::<usize>().unwrap());
                assert!(len <= 8 * MIB as usize);
                let mut body = vec![0; len];
                stream.read_exact(&mut body).unwrap();
                assert_eq!(headers["x-amz-content-sha256"], sha(&body));
                if probe {
                    assert_eq!(body, if i == 0 { MARKER } else { &[] });
                    let size = if i == 0 {
                        0
                    } else {
                        MARKER.len() + usize::from(case == Case::MismatchedProbe)
                    };
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nETag: \"test\"\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    continue;
                }
                let xml = match i {
                    0 => "<InitiateMultipartUploadResult><UploadId>one+/=</UploadId></InitiateMultipartUploadResult>",
                    1 | 2 => {
                        assert_eq!(len, if i == 1 { 8 * MIB as usize } else { 13 });
                        assert!(body.iter().all(|b| *b == 7));
                        ""
                    }
                    3 => {
                        let manifest = String::from_utf8(body).unwrap();
                        for part in 1..=2 {
                            assert!(manifest.contains(&format!("<PartNumber>{part}</PartNumber><ETag>&quot;part{part}&quot;</ETag>")));
                        }
                        if case == Case::UnclearReply {
                            "<CompleteMultipartUploadResult><ETag>final"
                        } else if fail {
                            " \n<Error><Code>InternalError</Code></Error>"
                        } else {
                            "<CompleteMultipartUploadResult><ETag>final</ETag></CompleteMultipartUploadResult>"
                        }
                    }
                    _ => "",
                };
                let status = match (case, step) {
                    (Case::RefusedPart, 1) => "403 Forbidden",
                    (Case::RetryPart, 2) | (Case::UnavailableAtCommit, 3) => "503 Service Unavailable",
                    (Case::Conflict, 3) => "412 Precondition Failed",
                    _ if i == 4 => "204 No Content",
                    _ => "200 OK",
                };
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nETag: \"part{i}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                    xml.len()
                )
                .unwrap();
            }
        });

        let settings = settings();
        let secrets = credentials();
        let mut target = Target::new(&settings, &secrets, "a.zip").unwrap();
        target.loopback = true;
        target.host = address.to_string();
        target.path = "/bucket/a.zip".into();
        target.agent = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let size = 8 * MIB + 13;
        let result = if probe {
            probe_target(&target, &Control::for_test())
        } else {
            send_backup(&target, size, &mut io::repeat(7).take(size), &Control::for_test())
        };
        server.join().unwrap();
        result
    }

    #[test]
    fn sends_two_signed_parts_then_commits() {
        fixture(Case::Multipart).unwrap();
    }

    #[test]
    fn only_transient_part_errors_repeat_the_same_numbered_put() {
        fixture(Case::RetryPart).unwrap();
        assert!(fixture(Case::RefusedPart).unwrap_err().contains("denied"));
    }

    #[test]
    fn uncertain_completions_require_review_and_are_not_aborted() {
        for case in [Case::UnclearReply, Case::UnavailableAtCommit] {
            let error = fixture(case).unwrap_err();
            assert_eq!(error, UNCONFIRMED);
            assert!(check_bucket(&error));
        }
        let error = fixture(Case::Conflict).unwrap_err();
        assert_eq!(error, CONFLICT);
        assert!(check_bucket(&error));
    }

    #[test]
    fn a_request_that_was_never_sent_may_be_tried_again_and_a_lost_answer_is_not_known() {
        let lost = |error: ureq::Error| transport_failed(error, true).message;
        let io = |kind: io::ErrorKind| ureq::Error::Io(kind.into());
        for error in [
            ureq::Error::HostNotFound,
            ureq::Error::ConnectionFailed,
            io(io::ErrorKind::ConnectionRefused),
            ureq::Error::Timeout(ureq::Timeout::Resolve),
            ureq::Error::Timeout(ureq::Timeout::Connect),
        ] {
            let said = lost(error);
            assert!(said.starts_with("S3 request failed") && !may_be_saved(&said), "{said}");
        }
        for error in [
            io(io::ErrorKind::ConnectionReset),
            ureq::Error::Timeout(ureq::Timeout::RecvResponse),
        ] {
            assert_eq!(lost(error), UNCONFIRMED);
        }
    }

    /// Sends a small file to a server that answers with `status`, and then says that a file of `there` bytes is there.
    fn small_beside(status: &'static str, there: Option<u64>) -> Result<(), String> {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut socket = listener.accept().unwrap().0;
            socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut stream = BufReader::new(&mut socket);
            let (mut create, mut length) = (false, 0);
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                let line = line.trim_end().to_ascii_lowercase();
                create |= line == "if-none-match: *";
                if let Some(value) = line.strip_prefix("content-length: ") {
                    length = value.parse().unwrap();
                }
                if line.is_empty() {
                    break;
                }
            }
            stream.read_exact(&mut vec![0; length]).unwrap();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nETag: \"one\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            assert!(create, "an upload never replaces what is there");
            drop(socket);
            if let Some(there) = there {
                let mut socket = listener.accept().unwrap().0;
                socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut stream = BufReader::new(&mut socket);
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                assert!(line.starts_with("HEAD /bucket/a.zip"), "{line}");
                while line.trim_end() != "" {
                    line.clear();
                    stream.read_line(&mut line).unwrap();
                }
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nETag: \"one\"\r\nContent-Length: {there}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        let (settings, secrets) = (settings(), credentials());
        let mut target = Target::new(&settings, &secrets, "a.zip").unwrap();
        target.loopback = true;
        target.host = address.to_string();
        target.path = "/bucket/a.zip".into();
        target.agent = Agent::config_builder().proxy(None).http_status_as_error(false).build().into();
        let result = send_backup(&target, 13, &mut io::repeat(7).take(13), &Control::for_test());
        server.join().unwrap();
        result
    }

    fn small(status: &'static str) -> Result<(), String> {
        small_beside(status, None)
    }

    #[test]
    fn a_small_file_whose_answer_was_lost_is_sent_again_and_found_there() {
        small("200 OK").unwrap();
        for status in ["503 Service Unavailable", "408 Request Timeout"] {
            let error = small(status).unwrap_err();
            assert!(may_be_saved(&error) && !check_bucket(&error), "the worker tries it again: {error}");
        }
        // The first try did arrive, so its name is taken by this very file.
        small_beside("412 Precondition Failed", Some(13)).unwrap();
        // Another size is no copy of it.
        assert_eq!(small_beside("412 Precondition Failed", Some(12)).unwrap_err(), CONFLICT);
        assert_eq!(small("409 Conflict").unwrap_err(), CONFLICT);
    }

    #[test]
    fn http_200_embedded_failure_aborts_only_this_multipart_upload() {
        assert_eq!(fixture(Case::EmbeddedError).unwrap_err(), BAD_RESPONSE);
    }

    #[test]
    fn probe_requires_matching_head_metadata() {
        fixture(Case::Probe).unwrap();
        assert!(fixture(Case::MismatchedProbe).unwrap_err().contains("different details"));
    }
}
