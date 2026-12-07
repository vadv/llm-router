//! Web Push (RFC 8030) delivery: aes128gcm content coding (RFC 8291),
//! VAPID auth (RFC 8292), and the alert rules that decide when to send.
//!
//! Everything a provider-specific detail needs lives with its driver; here
//! only the push wire format and the generic alert policy.

pub mod ece;
pub mod rules;
pub mod sender;
pub mod vapid;

/// One unit of work for the sender task: an alert fanout, a browser's test
/// push, or a digest of alerts the rate limits swallowed.
#[derive(Clone)]
pub struct PushJob {
    pub rule: String,
    pub title: String,
    pub body: String,
    /// Short stable meter id: `Topic` (undelivered collapse) and the
    /// notification `tag` (displayed collapse) share it.
    pub topic: String,
    /// Dashboard page to open on click, e.g. `#/balances?provider=kimi`.
    pub url: String,
    pub urgency: Urgency,
    pub ttl_secs: u32,
    /// Only this subscription id (test push); None = everyone subscribed to
    /// `rule`.
    pub only_subscription: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Urgency {
    VeryLow,
    Low,
    Normal,
    High,
}

impl Urgency {
    pub fn as_str(self) -> &'static str {
        match self {
            Urgency::VeryLow => "very-low",
            Urgency::Low => "low",
            Urgency::Normal => "normal",
            Urgency::High => "high",
        }
    }
}

/// The dashboard listens to this to reach the worker and the sender task.
/// Senders ignore a closed channel: a missing worker is never a request error.
#[derive(Clone)]
pub struct NotifyHub {
    pub cmd: tokio::sync::mpsc::Sender<crate::schedule::Cmd>,
    pub jobs: tokio::sync::mpsc::Sender<PushJob>,
}

impl NotifyHub {
    /// For tests: a hub whose messages go nowhere.
    pub fn detached() -> Self {
        let (cmd, cmd_rx) = tokio::sync::mpsc::channel(1);
        let (jobs, jobs_rx) = tokio::sync::mpsc::channel(1);
        // Keep the receivers alive: a test queue stays open and senders see
        // "queued", not "closed".
        std::mem::forget(cmd_rx);
        std::mem::forget(jobs_rx);
        NotifyHub { cmd, jobs }
    }
}

/// The push services the router may POST to. A subscription endpoint is
/// client-supplied, so an open list would be an SSRF hole.
pub fn endpoint_allowed(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    [
        "push.apple.com",
        "fcm.googleapis.com",
        "updates.push.services.mozilla.com",
    ]
    .iter()
    .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

/// base64url without padding — every web push value is encoded this way.
pub mod b64 {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    pub fn encode(data: &[u8]) -> String {
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[(n >> 6) as usize & 63] as char);
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[n as usize & 63] as char);
            }
        }
        out
    }

    pub fn decode(text: &str) -> Result<Vec<u8>, String> {
        let mut bits: u32 = 0;
        let mut acc = 0u32;
        let mut out = Vec::with_capacity(text.len() * 3 / 4);
        for c in text.bytes() {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'-' => 62,
                b'_' => 63,
                b'=' => continue,
                _ => return Err(format!("bad base64url byte {c:#x}")),
            };
            acc = (acc << 6) | v as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        if bits >= 6 || acc != 0 {
            return Err("trailing base64url bits".into());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_round_trips_the_rfc_values() {
        for raw in [
            b"".as_slice(),
            b"f",
            b"fo",
            b"foo",
            &[0xff, 0xfe, 0x00, 0x01],
        ] {
            assert_eq!(b64::decode(&b64::encode(raw)).unwrap(), raw, "{raw:?}");
        }
        assert_eq!(b64::encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn only_known_push_services_pass_the_allowlist() {
        assert!(endpoint_allowed("https://web.push.apple.com/abc"));
        assert!(endpoint_allowed("https://fcm.googleapis.com/fcm/send/x"));
        assert!(endpoint_allowed(
            "https://updates.push.services.mozilla.com/w/x"
        ));
        assert!(!endpoint_allowed("http://fcm.googleapis.com/x"));
        assert!(!endpoint_allowed("https://evil.example/fcm.googleapis.com"));
        assert!(!endpoint_allowed("https://127.0.0.1:8090/collect"));
    }
}
