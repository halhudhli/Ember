//! Minimal, complete SRT parser for the Phase 0a bench.
//! Handles UTF-8 BOM, CRLF, multi-line cues and inline HTML tags
//! (tags are stripped; styling is Phase 0b/2 work).

#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

pub fn parse_srt(input: &str) -> Vec<Cue> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut cues = Vec::new();
    for block in input.replace("\r\n", "\n").split("\n\n") {
        let mut lines = block.lines().filter(|l| !l.trim().is_empty());
        let Some(first) = lines.next() else { continue };
        // First line is either the numeric index or the timing line itself.
        let timing = if first.contains("-->") {
            first.to_string()
        } else {
            match lines.next() {
                Some(t) => t.to_string(),
                None => continue,
            }
        };
        let Some((start, end)) = timing.split_once("-->") else { continue };
        let (Some(start_ms), Some(end_ms)) = (parse_timestamp(start), parse_timestamp(end))
        else {
            continue;
        };
        let text: Vec<String> = lines.map(|l| strip_tags(l.trim())).collect();
        if text.is_empty() {
            continue;
        }
        cues.push(Cue {
            start_ms,
            end_ms,
            text: text.join("\n"),
        });
    }
    cues.sort_by_key(|c| c.start_ms);
    cues
}

fn parse_timestamp(raw: &str) -> Option<u64> {
    // "00:01:23,456" possibly followed by positioning metadata.
    let raw = raw.trim().split_whitespace().next()?;
    let (hms, ms) = raw.split_once(',').or_else(|| raw.split_once('.'))?;
    let mut parts = hms.split(':');
    let h: u64 = parts.next()?.parse().ok()?;
    let m: u64 = parts.next()?.parse().ok()?;
    let s: u64 = parts.next()?.parse().ok()?;
    let ms: u64 = ms.parse().ok()?;
    Some(((h * 60 + m) * 60 + s) * 1000 + ms)
}

fn strip_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_tag = false;
    for ch in line.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

pub fn cue_at(cues: &[Cue], position_ms: u64) -> Option<&Cue> {
    cues.iter()
        .find(|c| position_ms >= c.start_ms && position_ms < c.end_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arabic_and_mixed_cues() {
        let srt = "\u{feff}1\r\n00:00:01,000 --> 00:00:03,500\r\nالسَّلَامُ عَلَيْكُمْ\r\n\r\n2\n00:00:04,000 --> 00:00:06,000\nقال <i>hello</i> سنة 2026\nسطر ثانٍ\n";
        let cues = parse_srt(srt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1000);
        assert_eq!(cues[0].text, "السَّلَامُ عَلَيْكُمْ");
        assert_eq!(cues[1].text, "قال hello سنة 2026\nسطر ثانٍ");
        assert_eq!(cue_at(&cues, 2000).unwrap().text, cues[0].text);
        assert!(cue_at(&cues, 9000).is_none());
    }
}
