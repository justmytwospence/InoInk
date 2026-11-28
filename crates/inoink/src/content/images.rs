//! Bounded image download and normalization.

use crate::error::{Error, Result};
use image::{DynamicImage, ImageFormat, ImageReader};
use std::io::{self, Cursor, Read};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use url::Url;

#[derive(Clone, Debug)]
pub struct ImageLimits {
    /// Largest compressed download.
    pub max_bytes: usize,
    /// Largest decoded size in pixels.
    pub max_pixels: u64,
    /// Larger images are downscaled to fit.
    pub max_width: u32,
    pub max_height: u32,
    pub max_redirects: usize,
    /// Transient failures are retried up to this many attempts in total.
    pub attempts: usize,
}

impl Default for ImageLimits {
    fn default() -> Self {
        ImageLimits {
            max_bytes: 16 * 1024 * 1024,
            max_pixels: 32_000_000,
            max_width: 1800,
            max_height: 2400,
            max_redirects: 5,
            attempts: 3,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Fetched {
    pub status: u16,
    pub content_type: Option<String>,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

/// One HTTP GET without following redirects and without any credentials.
pub trait Fetcher: Send + Sync {
    fn get(&self, url: &Url, max_bytes: usize) -> Result<Fetched>;

    fn get_with_timeout(&self, url: &Url, max_bytes: usize, _timeout: Duration) -> Result<Fetched> {
        self.get(url, max_bytes)
    }

    /// Charges the HTTP body bytes read by this request (before content decoding), including
    /// partial reads on failure. Implementations may conservatively charge an upper bound.
    /// The default only knows about complete bodies returned by `get_with_timeout`.
    fn get_with_timeout_counted(&self, url: &Url, max_bytes: usize, timeout: Duration, received: &mut usize) -> Result<Fetched> {
        let fetched = self.get_with_timeout(url, max_bytes, timeout)?;
        *received = received.saturating_add(fetched.body.len());
        Ok(fetched)
    }
}

pub fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_multicast()
                || v.octets()[0] == 0
                || (v.octets()[0] == 100 && (v.octets()[1] & 0xc0) == 64) // 100.64/10 CGNAT
        }
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return is_private_ip(&IpAddr::V4(m));
            }
            v.is_loopback()
                || v.is_unspecified()
                || v.is_multicast()
                || (v.segments()[0] & 0xfe00) == 0xfc00
                || (v.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// True for URLs that must never be fetched: non-http(s), local names and private addresses.
pub fn is_blocked_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return true;
    }
    match url.host() {
        None => true,
        Some(url::Host::Ipv4(ip)) => is_private_ip(&IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_private_ip(&IpAddr::V6(ip)),
        Some(url::Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost"
                || d.ends_with(".localhost")
                || d.ends_with(".local")
                || d.ends_with(".internal")
                || d.ends_with(".lan")
                || d.ends_with(".home.arpa")
                || !d.contains('.')
        }
    }
}

/// Follows redirects manually, re-validating every hop (redirect-based SSRF).
pub fn fetch_following(f: &dyn Fetcher, start: &Url, limits: &ImageLimits, cancel: &AtomicBool) -> Result<Fetched> {
    let mut url = start.clone();
    for _ in 0..=limits.max_redirects {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Retryable("cancelled".into()));
        }
        if is_blocked_url(&url) {
            return Err(Error::InvalidRequest("blocked address".into()));
        }
        let r = f.get(&url, limits.max_bytes)?;
        match r.status {
            200..=299 => return Ok(r),
            301 | 302 | 303 | 307 | 308 => {
                let loc = r.location.ok_or_else(|| Error::InvalidRequest("redirect without location".into()))?;
                url = url.join(&loc).map_err(|_| Error::InvalidRequest("bad redirect".into()))?;
            }
            408 | 425 | 429 | 500..=599 => return Err(Error::Retryable(format!("status {}", r.status))),
            s => return Err(Error::InvalidRequest(format!("status {s}"))),
        }
    }
    Err(Error::InvalidRequest("too many redirects".into()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Normalized {
    pub bytes: Vec<u8>,
    /// `png` or `jpg`.
    pub ext: &'static str,
    pub width: u32,
    pub height: u32,
}

/// Validates by magic bytes and size limits, then keeps PNG/JPEG as they are (unless too large)
/// and converts GIF/WebP to PNG (first frame). SVG is rasterized to PNG. Everything else is rejected.
pub fn normalize_image(bytes: &[u8], limits: &ImageLimits) -> Result<Normalized> {
    if super::svg::is_svg(bytes) {
        return super::svg::rasterize(bytes, limits);
    }
    normalize_raster_image(bytes, limits)
}

/// Linked pages only accept raster formats; SVG can contain independently decoded images.
pub(crate) fn normalize_raster_image(bytes: &[u8], limits: &ImageLimits) -> Result<Normalized> {
    let format = image::guess_format(bytes).map_err(|_| Error::Unsupported("unrecognized image format".into()))?;
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP) {
        return Err(Error::Unsupported("unsupported image format".into()));
    }
    let reader = ImageReader::with_format(Cursor::new(bytes), format);
    let (w, h) = reader.into_dimensions().map_err(|e| Error::Data(format!("bad image: {e}")))?;
    if w == 0 || h == 0 || (w as u64) * (h as u64) > limits.max_pixels {
        return Err(Error::Unsupported("image is too large".into()));
    }
    let direct = matches!(format, ImageFormat::Png | ImageFormat::Jpeg);
    if direct && w <= limits.max_width && h <= limits.max_height {
        // Make sure it actually decodes before we publish it.
        decode(bytes, format)?;
        let ext = if format == ImageFormat::Png { "png" } else { "jpg" };
        return Ok(Normalized { bytes: bytes.to_vec(), ext, width: w, height: h });
    }
    let mut img = decode(bytes, format)?;
    if w > limits.max_width || h > limits.max_height {
        img = img.resize(limits.max_width, limits.max_height, image::imageops::FilterType::Triangle);
    }
    let (ow, oh) = (img.width(), img.height());
    let mut out = Vec::new();
    if format == ImageFormat::Jpeg {
        let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
        rgb.write_with_encoder(enc).map_err(|e| Error::Data(format!("encode failed: {e}")))?;
        Ok(Normalized { bytes: out, ext: "jpg", width: ow, height: oh })
    } else {
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).map_err(|e| Error::Data(format!("encode failed: {e}")))?;
        Ok(Normalized { bytes: out, ext: "png", width: ow, height: oh })
    }
}

fn decode(bytes: &[u8], format: ImageFormat) -> Result<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(|e| Error::Data(format!("bad image: {e}")))
}

#[derive(Debug, PartialEq, Eq)]
pub enum DownloadError {
    /// Will not succeed on retry (blocked, unsupported, too large, 4xx).
    Permanent(String),
    /// Exhausted retries on network/server trouble; worth retrying later.
    Transient(String),
    Cancelled,
}

/// Downloads and normalizes one image with bounded retries.
pub fn download_image(
    f: &dyn Fetcher,
    url: &Url,
    limits: &ImageLimits,
    cancel: &AtomicBool,
    sleep: &dyn Fn(Duration),
) -> std::result::Result<Normalized, DownloadError> {
    let mut last = String::from("failed");
    for attempt in 0..limits.attempts.max(1) {
        if cancel.load(Ordering::Relaxed) {
            return Err(DownloadError::Cancelled);
        }
        match fetch_following(f, url, limits, cancel) {
            Ok(r) => {
                if r.body.len() > limits.max_bytes {
                    return Err(DownloadError::Permanent("image is too large".into()));
                }
                return normalize_image(&r.body, limits).map_err(|e| DownloadError::Permanent(e.to_string()));
            }
            Err(Error::Offline) => {
                last = "offline".into();
            }
            Err(Error::Retryable(m)) if m == "cancelled" => return Err(DownloadError::Cancelled),
            Err(Error::Retryable(m)) | Err(Error::UnknownOutcome(m)) => {
                last = m;
            }
            Err(e) => return Err(DownloadError::Permanent(e.to_string())),
        }
        if attempt + 1 < limits.attempts {
            sleep(Duration::from_millis(500 * (1 << attempt)));
        }
    }
    Err(DownloadError::Transient(last))
}

/// A resolver that refuses to connect to private addresses, closing the DNS-rebinding gap that
/// name-based checks leave open.
#[derive(Debug, Default)]
struct GuardedResolver {
    inner: ureq::unversioned::resolver::DefaultResolver,
}

impl ureq::unversioned::resolver::Resolver for GuardedResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let all = self.inner.resolve(uri, config, timeout)?;
        let mut out = self.empty();
        for a in all.iter() {
            if !is_private_ip(&a.ip()) {
                out.push(*a);
            }
        }
        if out.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(out)
    }
}

/// What page and image downloads identify as. Many sites refuse anything that does not look
/// like a browser (Hacker News links often answer 401 or 403 otherwise).
pub const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Linux; Android 14; Kobo) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

/// Real fetcher: 10 s connect, 30 s total, no redirects, no credentials, public addresses only.
pub struct UreqFetcher {
    agent: ureq::Agent,
}

impl UreqFetcher {
    pub fn new(user_agent: &str) -> UreqFetcher {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(30)))
            .user_agent(user_agent)
            .build();
        let agent = ureq::Agent::with_parts(config, ureq::unversioned::transport::DefaultConnector::default(), GuardedResolver::default());
        UreqFetcher { agent }
    }

    fn fetch(&self, url: &Url, max_bytes: usize, timeout: Duration, received: Option<&mut usize>) -> Result<Fetched> {
        let mut resp = self
            .agent
            .get(url.as_str())
            .config()
            .timeout_connect(Some(timeout.min(Duration::from_secs(10))))
            .timeout_global(Some(timeout))
            .build()
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.9")
            .call()
            .map_err(|e| match e {
                ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => Error::Offline,
                ureq::Error::Timeout(_) => Error::Retryable("the site did not answer in time".into()),
                ureq::Error::Io(e) => Error::Retryable(format!("network error ({})", e.kind())),
                other => Error::Retryable(other.to_string().chars().take(60).collect()),
            })?;
        let status = resp.status().as_u16();
        let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(String::from);
        let location = resp.headers().get("location").and_then(|v| v.to_str().ok()).map(String::from);
        // Do not drain redirect/error bodies. The budget covers consumed response payload,
        // not HTTP framing, headers, or transport read-ahead.
        let body = if (200..300).contains(&status) && status != 204 {
            let mut ignored = 0;
            let probe_limit = (max_bytes as u64).saturating_add(1);
            let count = match (received, resp.body().content_length()) {
                (Some(_), Some(len)) if len > max_bytes as u64 => return Err(Error::Unsupported("download is too large".into())),
                (Some(received), Some(_)) => received,
                (Some(received), None) => {
                    // ureq hides the encoded length for gzip and exposes only decoded reads.
                    // Charge the full input cap, even on failure.
                    *received = received.saturating_add(max_bytes);
                    &mut ignored
                }
                (None, _) => &mut ignored,
            };
            // ureq errors once its limit is reached, before asking the underlying reader
            // whether it's at EOF. Allow one extra byte to probe. Identity bodies are also
            // bounded by read_body; ureq's multi-member gzip decoder reads through input EOF.
            let reader = resp.body_mut().with_config().limit(probe_limit).reader();
            read_body(reader, max_bytes, count)?
        } else {
            Vec::new()
        };
        Ok(Fetched { status, content_type, location, body })
    }
}

impl Fetcher for UreqFetcher {
    fn get(&self, url: &Url, max_bytes: usize) -> Result<Fetched> {
        self.get_with_timeout(url, max_bytes, Duration::from_secs(30))
    }

    fn get_with_timeout(&self, url: &Url, max_bytes: usize, timeout: Duration) -> Result<Fetched> {
        self.fetch(url, max_bytes, timeout, None)
    }

    fn get_with_timeout_counted(&self, url: &Url, max_bytes: usize, timeout: Duration, received: &mut usize) -> Result<Fetched> {
        self.fetch(url, max_bytes, timeout, Some(received))
    }
}

fn read_body(reader: impl Read, max_bytes: usize, received: &mut usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    // ureq limits the input before decompression; bound the decoded bytes as well.
    let result = reader.take((max_bytes as u64).saturating_add(1)).read_to_end(&mut body).map_err(ureq::Error::from);
    let bytes = match &result {
        Err(ureq::Error::BodyExceedsLimit(limit)) => body.len().max(usize::try_from(*limit).unwrap_or(usize::MAX)),
        _ => body.len(),
    };
    *received = received.saturating_add(bytes);
    let timeout = || Error::Retryable("the response body did not arrive in time".into());
    match result {
        Ok(_) if body.len() <= max_bytes => Ok(body),
        Ok(_) | Err(ureq::Error::BodyExceedsLimit(_)) => Err(Error::Unsupported("download is too large".into())),
        Err(ureq::Error::Timeout(_)) => Err(timeout()),
        Err(ureq::Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut => Err(timeout()),
        Err(_) => Err(Error::Retryable("read failed".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_timeout_keeps_partial_bytes_and_reports_timeout() {
        for timeout in [ureq::Error::Timeout(ureq::Timeout::Global).into_io(), io::ErrorKind::TimedOut.into()] {
            let reader = (&b"partial"[..]).chain(FailingRead(Some(timeout)));
            let mut received = 0;
            assert!(matches!(
                read_body(reader, 100, &mut received),
                Err(Error::Retryable(message)) if message == "the response body did not arrive in time"
            ));
            assert_eq!(received, 7);
        }
    }

    #[test]
    fn counted_http_bodies_bound_encoded_gzip_bytes_even_on_failure() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        // gzip("small"): the encoded body costs more than the decoded bytes.
        const GZIP: &[u8] = b"\x1f\x8b\x08\0\0\0\0\0\0\xff\x2b\xce\x4d\xcc\xc9\x01\0\x13\xea\x45\x75\x05\0\0\0";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            for (coding, chunked, body) in [
                ("gzip", false, GZIP),
                ("gzip", false, GZIP),
                ("identity", false, b"small" as &[u8]),
                ("gzip", false, GZIP),
                ("gzip", false, GZIP),
                ("gzip", false, GZIP),
                ("identity", true, b"small"),
                ("identity", true, b"small"),
                ("gzip", true, GZIP),
                ("gzip", true, GZIP),
            ] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&conn).lines();
                while !lines.next().unwrap().unwrap().is_empty() {}
                let framing = if chunked { "Transfer-Encoding: chunked".into() } else { format!("Content-Length: {}", body.len()) };
                let mut response =
                    format!("HTTP/1.1 200 OK\r\nContent-Encoding: {coding}\r\n{framing}\r\nConnection: close\r\n\r\n").into_bytes();
                if chunked {
                    write!(response, "{:x}\r\n", body.len()).unwrap();
                }
                response.extend_from_slice(body);
                if chunked {
                    response.extend_from_slice(b"\r\n0\r\n\r\n");
                }
                conn.write_all(&response).unwrap();
            }
        });
        // Use a loopback-capable agent for this test only; production uses GuardedResolver.
        let fetcher = UreqFetcher { agent: ureq::Agent::config_builder().proxy(None).build().into() };
        let timeout = Duration::from_secs(5);
        let mut received = 0;
        let response = fetcher.get_with_timeout_counted(&url, 32, timeout, &mut received).unwrap();
        assert_eq!(response.body, b"small");
        assert_eq!(received, 32);
        assert!(matches!(fetcher.get_with_timeout_counted(&url, 16, timeout, &mut received), Err(Error::Unsupported(_))));
        assert_eq!(received, 48);
        let response = fetcher.get_with_timeout_counted(&url, 5, timeout, &mut received).unwrap();
        assert_eq!(response.body, b"small");
        assert_eq!(received, 53);
        assert_eq!(fetcher.get_with_timeout(&url, 32, timeout).unwrap().body, b"small");

        for cap in [GZIP.len(), b"small".len(), GZIP.len()] {
            let mut received = 0;
            let exact = fetcher.get_with_timeout_counted(&url, cap, timeout, &mut received).unwrap();
            assert_eq!(exact.body, b"small");
            assert_eq!(received, cap);
            let overflow = fetcher.get_with_timeout_counted(&url, cap - 1, timeout, &mut received);
            assert!(matches!(overflow, Err(Error::Unsupported(_))), "accepted an extra byte: {overflow:?}");
            assert_eq!(received, 2 * cap - 1);
        }
        server.join().unwrap();
    }

    struct FailingRead(Option<io::Error>);

    impl Read for FailingRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(self.0.take().unwrap())
        }
    }
}
