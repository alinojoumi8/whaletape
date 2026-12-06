//! News Radar, step 2: turn many articles about one event into one story.
//!
//! Pure functions, no network and no database. A title is normalized (lower
//! case, the trailing " - Publisher" that aggregators add removed, punctuation
//! dropped), then two titles are one story when their normalized forms are
//! equal or their word sets overlap enough.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

/// Two titles are one story at or above this word-set overlap.
pub const SAME_STORY_JACCARD: f64 = 0.6;
/// A story stops taking new articles this long after it was last seen.
pub const STORY_WINDOW_MS: i64 = 6 * 60 * 60_000;
/// Longest title and snippet kept; the rest is cut.
pub const MAX_TITLE_CHARS: usize = 300;
pub const MAX_SNIPPET_CHARS: usize = 500;

/// Words that carry no meaning for matching.
const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "to", "of", "in", "on", "for", "and", "or", "as", "at", "by", "is", "are", "be", "its", "it", "with", "from", "after", "amid", "says",
    "say", "said", "source", "sources", "report", "reports", "reportedly", "new", "over", "into", "that", "this", "will", "has", "have",
];

/// Remove tags and entities from feed text, collapse spaces, and cut it to `max` characters.
pub fn clean_text(raw: &str, max: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max * 4));
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if in_tag => {}
            _ => out.push(ch),
        }
    }
    let out = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#8217;", "'")
        .replace("&#8216;", "'")
        .replace("&#8220;", "\"")
        .replace("&#8221;", "\"")
        .replace("&#8211;", "-")
        .replace("&#8212;", "-");
    let out = decode_numeric_entities(&out);
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// Turn `&#36;` and `&#x24;` into the characters they stand for; leave anything else as written.
pub fn decode_numeric_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("&#") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let end = after.find(';').filter(|e| *e <= 8);
        let decoded = end.and_then(|e| {
            let body = &after[..e];
            let code = if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) { u32::from_str_radix(hex, 16).ok() } else { body.parse::<u32>().ok() };
            code.and_then(char::from_u32).map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) if !c.is_control() || c == '\n' => {
                out.push(c);
                rest = &after[e + 1..];
            }
            _ => {
                out.push_str("&#");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Drop the " - Publisher" or " | Publisher" tail that news aggregators append.
pub fn strip_publisher_suffix(title: &str) -> &str {
    for sep in [" - ", " | ", " — ", " – "] {
        if let Some(pos) = title.rfind(sep) {
            let tail = &title[pos + sep.len()..];
            let head = &title[..pos];
            // A publisher name is short and the headline before it is not.
            if tail.split_whitespace().count() <= 4 && tail.chars().count() <= 40 && head.split_whitespace().count() >= 4 {
                return head;
            }
        }
    }
    title
}

/// Lower case, no publisher tail, no punctuation, single spaces.
pub fn normalize_title(title: &str) -> String {
    let base = strip_publisher_suffix(title.trim());
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_alphanumeric() {
            out.extend(ch.to_lowercase());
        } else if ch == '$' || ch == '%' {
            // Keep money and percent signs out but do not join the words around them.
            out.push(' ');
        } else if ch == '\'' || ch == '’' {
            // "AI's" and "AIs" are the same word.
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A short stable id for a normalized title.
pub fn title_hash(normalized: &str) -> String {
    let digest = Sha256::digest(normalized.as_bytes());
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// "25m", "25 million" and "25mn" are the same amount in a headline.
fn canonical_token(tok: &str) -> String {
    match tok {
        "million" | "mn" | "mln" => "m".to_string(),
        "billion" | "bn" | "bln" => "b".to_string(),
        "pays" | "paid" | "transfers" | "transferred" | "sends" | "sent" => "pay".to_string(),
        "bitcoin" => "btc".to_string(),
        "ethereum" | "ether" => "eth".to_string(),
        _ => {
            // "25m" -> "25" + "m" is handled by the caller; here only trim a plural "s".
            if tok.len() > 4 && tok.ends_with('s') && !tok.ends_with("ss") {
                tok[..tok.len() - 1].to_string()
            } else {
                tok.to_string()
            }
        }
    }
}

/// The meaningful words of a normalized title.
pub fn tokens(normalized: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for raw in normalized.split_whitespace() {
        if STOP_WORDS.contains(&raw) {
            continue;
        }
        // Split "25m" into "25" and "m" so it meets "25 million".
        let digits_end = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
        if digits_end > 0 && digits_end < raw.len() {
            out.insert(raw[..digits_end].to_string());
            out.insert(canonical_token(&raw[digits_end..]));
        } else {
            out.insert(canonical_token(raw));
        }
    }
    out
}

/// Share of words two titles have in common, 0 to 1.
pub fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = (a.len() + b.len()) as f64 - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// What the clusterer remembers of one story.
#[derive(Clone, Debug)]
pub struct StoryKey {
    pub id: i64,
    pub norm: String,
    pub tokens: HashSet<String>,
    pub last_seen: i64,
}

/// The story a new title belongs to, if any is close enough and recent enough.
pub fn find_story(stories: &[StoryKey], norm: &str, toks: &HashSet<String>, now: i64) -> Option<i64> {
    let mut best: Option<(f64, i64)> = None;
    for s in stories {
        if now - s.last_seen > STORY_WINDOW_MS {
            continue;
        }
        if s.norm == norm {
            return Some(s.id);
        }
        // Very short titles match by accident; ask for an exact match there.
        if toks.len() < 4 || s.tokens.len() < 4 {
            continue;
        }
        let sim = jaccard(&s.tokens, toks);
        if sim >= SAME_STORY_JACCARD && best.is_none_or(|(b, _)| sim > b) {
            best = Some((sim, s.id));
        }
    }
    best.map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: i64, title: &str, at: i64) -> StoryKey {
        let norm = normalize_title(title);
        StoryKey { id, tokens: tokens(&norm), norm, last_seen: at }
    }

    #[test]
    fn strips_publisher_tail() {
        assert_eq!(strip_publisher_suffix("Bitcoin falls below $40,000 as traders flee - Reuters"), "Bitcoin falls below $40,000 as traders flee");
        assert_eq!(strip_publisher_suffix("Short - title"), "Short - title");
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize_title("AI’s First Victim May Turn Out to Be Crypto: Merryn Talks Money - Bloomberg.com"), "ais first victim may turn out to be crypto merryn talks money");
    }

    #[test]
    fn cleans_feed_text() {
        assert_eq!(clean_text("<p>Hello&nbsp;&amp; <b>bye</b></p>", 100), "Hello & bye");
        assert_eq!(clean_text("abcdef", 3), "abc");
        assert_eq!(clean_text("net &#036;BTC &#x24;1 Musk&#39;s &#99999999; &#;", 100), "net $BTC $1 Musk's &#99999999; &#;");
    }

    #[test]
    fn merges_same_event_from_two_publishers() {
        let a = "Trump Media transfers $25 million to cover Blockchain.com margin call, source says - Reuters";
        let b = "Trump Media pays $25M to cover Blockchain.com margin call: Reuters - TradingView";
        let stories = vec![key(7, a, 1_000)];
        let norm = normalize_title(b);
        assert_eq!(find_story(&stories, &norm, &tokens(&norm), 2_000), Some(7));
    }

    #[test]
    fn keeps_unrelated_stories_apart() {
        let stories = vec![key(1, "Solana DeFi sees $33M liquidations amid market selloff - Crypto Briefing", 1_000)];
        let norm = normalize_title("Anthropic, OpenAI Say AI-Found Encryption Flaws Pose No Immediate Threat");
        assert_eq!(find_story(&stories, &norm, &tokens(&norm), 2_000), None);
    }

    #[test]
    fn old_stories_do_not_take_new_articles() {
        let t = "Federal Reserve holds rates steady at December meeting";
        let stories = vec![key(1, t, 0)];
        let norm = normalize_title(t);
        assert_eq!(find_story(&stories, &norm, &tokens(&norm), STORY_WINDOW_MS + 1), None);
        assert_eq!(find_story(&stories, &norm, &tokens(&norm), STORY_WINDOW_MS), Some(1));
    }

    #[test]
    fn hash_is_stable_and_short() {
        let h = title_hash("bitcoin falls");
        assert_eq!(h.len(), 24);
        assert_eq!(h, title_hash("bitcoin falls"));
    }
}
