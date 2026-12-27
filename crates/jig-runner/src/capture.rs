//! What a running command's output keeps in memory: the tail, and the lines that report a failure.
//!
//! A battery that runs several runners one after the other (`go test`, then a web `vitest` that logs a
//! lot) pushes the failure of the first out of any tail. So besides the last bytes, the lines the
//! output printed where it reported a failure (see [`jig_heal::is_failure_line`]) are kept, with a few
//! lines after each, for as long as the budget lasts. [`Capture::finish`] joins both, in output order.

use jig_heal::is_failure_line;

/// Bytes of tail kept.
pub const TAIL: usize = 16 * 1024;
/// Bytes of failure lines kept besides the tail.
const DIGEST: usize = 16 * 1024;
/// Lines kept after a failure line (a Go test prints its message just below `--- FAIL`).
const CONTEXT: usize = 8;
/// The longest line judged and kept whole.
const LINE: usize = 2048;
/// Printed where the output continues after bytes that were not kept.
const GAP: &str = "[… salida omitida …]\n";

#[derive(Default)]
pub struct Capture {
    /// The last bytes (between `TAIL` and `2 * TAIL` while it grows).
    tail: Vec<u8>,
    /// Bytes seen so far.
    total: u64,
    /// The line being read, cut at `LINE`, and where it began.
    line: Vec<u8>,
    line_start: u64,
    /// Lines of context still owed to the last failure line.
    context: usize,
    /// `(offset of the line's first byte, offset after its newline, the line cut at LINE)`.
    digest: Vec<(u64, u64, Vec<u8>)>,
    digest_bytes: usize,
}

impl Capture {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.line.len() < LINE {
                self.line.push(b);
            }
            self.total += 1;
            if b == b'\n' {
                self.end_line();
            }
        }
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > 2 * TAIL {
            let excess = self.tail.len() - TAIL;
            self.tail.drain(..excess);
        }
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.line);
        let (start, end) = (self.line_start, self.total);
        self.line_start = self.total;
        let text = String::from_utf8_lossy(&line);
        let marker = is_failure_line(&text);
        if !marker && self.context == 0 {
            return;
        }
        self.context = if marker {
            CONTEXT
        } else {
            self.context.saturating_sub(1)
        };
        if self.digest_bytes + line.len() <= DIGEST {
            self.digest_bytes += line.len();
            self.digest.push((start, end, line));
        }
    }

    /// The output: the failure lines that fall before the tail, then the tail. When nothing was dropped, or
    /// no failure line was dropped, it is the tail alone.
    pub fn finish(&self) -> String {
        let keep = self.tail.len().min(TAIL);
        let tail = &self.tail[self.tail.len() - keep..];
        let tail_start = self.total - keep as u64;
        let mut out = Vec::new();
        let mut next = 0u64;
        for (start, end, line) in &self.digest {
            let end = *end;
            if end > tail_start {
                break;
            }
            if *start != next {
                out.extend_from_slice(GAP.as_bytes());
            }
            out.extend_from_slice(line);
            next = end;
        }
        if !out.is_empty() {
            out.extend_from_slice(GAP.as_bytes());
        }
        out.extend_from_slice(tail);
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// The longest line an excerpt keeps whole.
const EXCERPT_LINE: usize = 300;
/// Lines of the failure stretch and of the end an excerpt keeps when it has to choose.
const EXCERPT_HEAD_LINES: usize = 24;
const EXCERPT_TAIL_LINES: usize = 10;

/// At most `limit` bytes of `output` for a report. The end of the output when it shows no failure; otherwise the
/// stretch that starts at the first failure line, then a few last lines. The end alone would show the last runner's
/// summary (`web test: Done`) and not the test that failed.
pub fn excerpt(output: &str, limit: usize) -> String {
    if output.len() <= limit {
        return output.to_string();
    }
    let lines: Vec<&str> = output.lines().collect();
    let Some(first) = lines.iter().position(|l| is_failure_line(l)) else {
        return last_bytes(output, limit);
    };
    let from = first.saturating_sub(1);
    let whole = lines[from..].join("\n");
    if whole.len() <= limit {
        return whole;
    }
    let (head_room, tail_room) = (limit * 3 / 4 - GAP.len(), limit / 4);
    let mut head = Vec::new();
    let mut used = 0;
    for l in lines[from..].iter().take(EXCERPT_HEAD_LINES) {
        let l = clip(l, EXCERPT_LINE);
        if used + l.len() + 1 > head_room {
            break;
        }
        used += l.len() + 1;
        head.push(l);
    }
    let mut tail = Vec::new();
    used = 0;
    for l in lines.iter().rev().take(EXCERPT_TAIL_LINES) {
        let l = clip(l, EXCERPT_LINE);
        if used + l.len() + 1 > tail_room {
            break;
        }
        used += l.len() + 1;
        tail.push(l);
    }
    tail.reverse();
    let mut out = head.join("\n");
    out.push('\n');
    out.push_str(GAP.trim_end());
    out.push('\n');
    out.push_str(&tail.join("\n"));
    out
}

/// Which of `lines` a short view of a failing output shows, in order and at most `max` of them: the first
/// lines that report a failure, with what follows each, and then the end. The end alone when none does.
pub fn excerpt_lines(lines: &[&str], max: usize) -> Vec<usize> {
    let all = lines.len();
    if all <= max {
        return (0..all).collect();
    }
    let tail_from = all - max / 3;
    let head = max - max / 3;
    let mut picked: Vec<usize> = Vec::new();
    for (i, line) in lines[..tail_from].iter().enumerate() {
        if picked.len() >= head {
            break;
        }
        if is_failure_line(line) {
            let from = picked.last().map_or(i, |last| i.max(last + 1));
            picked.extend(from..(i + 4).min(tail_from));
        }
    }
    if picked.is_empty() {
        return (all - max..all).collect();
    }
    picked.truncate(head);
    picked.extend(tail_from..all);
    picked
}

fn last_bytes(text: &str, limit: usize) -> String {
    let mut cut = text.len() - limit;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    text[cut..].to_string()
}

fn clip(line: &str, max: usize) -> &str {
    let mut end = line.len().min(max);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    &line[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_in_chunks(c: &mut Capture, text: &str) {
        for chunk in text.as_bytes().chunks(8192) {
            c.feed(chunk);
        }
    }

    #[test]
    fn a_short_output_is_kept_whole_and_unmarked() {
        let mut c = Capture::default();
        feed_in_chunks(
            &mut c,
            "--- FAIL: TestX (0.00s)\n    x_test.go:1: boom\nFAIL\n",
        );
        assert_eq!(
            c.finish(),
            "--- FAIL: TestX (0.00s)\n    x_test.go:1: boom\nFAIL\n"
        );
    }

    #[test]
    fn a_noisy_output_without_failure_lines_is_only_its_tail() {
        let mut c = Capture::default();
        let text: String = (0..40000)
            .map(|i| format!("line {i} of a very long and noisy output ----------\n"))
            .collect();
        feed_in_chunks(&mut c, &text);
        let out = c.finish();
        assert!(out.len() <= TAIL, "{}", out.len());
        assert!(out.contains("line 39999 of"));
        assert!(!out.contains("line 0 of"));
        assert!(!out.contains("omitida"));
    }

    #[test]
    fn a_failure_scrolled_out_by_later_noise_is_kept_in_order() {
        let mut c = Capture::default();
        let mut text = String::from(
            "== go test\n--- FAIL: TestTelemetry (4.44s)\n    --- FAIL: TestTelemetry/new-group-alert (0.02s)\n        telemetry_test.go:641: new group: 0 alerts, want 1\nFAIL\nFAIL\tx/telemetry\t4.8s\nok  \tx/api\t3s\n== vitest\n",
        );
        for i in 0..2000 {
            text.push_str(&format!(
                "web test: An update to MemberBar {i} inside a test was not wrapped in act(...).\n"
            ));
        }
        text.push_str("web test:  Tests  904 passed (904)\nweb test: Done\n");
        feed_in_chunks(&mut c, &text);
        let out = c.finish();
        let fail = out
            .find("--- FAIL: TestTelemetry (4.44s)")
            .expect("the failure");
        let msg = out
            .find("new group: 0 alerts, want 1")
            .expect("its message");
        let pkg = out.find("FAIL\tx/telemetry").expect("the package line");
        let end = out.find("web test: Done").expect("the tail");
        assert!(fail < msg && msg < pkg && pkg < end, "{out}");
        assert!(out.contains("omitida"));
        assert!(out.ends_with("web test: Done\n"));
        // What it names is what the analyzers read.
        assert_eq!(
            jig_heal::failing_tests(&out),
            vec!["TestTelemetry", "TestTelemetry/new-group-alert"]
        );
    }

    /// A real cut (small) of what the pilot's battery printed: Go first, then vitest with its `act` warnings.
    fn real_battery_output() -> String {
        let mut t = String::from(
            "== go test (95 selectors, template jigpilot_t_x)\nok  \tgithub.com/x/backend/internal/api\t30.361s\n--- FAIL: TestTelemetry (4.44s)\n    --- FAIL: TestTelemetry/new-group-alert (0.02s)\n        telemetry_test.go:641: new group: 0 alerts, want 1\nFAIL\nFAIL\tgithub.com/x/backend/internal/telemetry\t4.805s\nFAIL\n== vitest (web + packages)\n",
        );
        for _ in 0..120 {
            t.push_str("web test: stderr | components/shell/member-bar.test.tsx > MemberBar > shows the counts\nweb test: An update to MemberBar inside a test was not wrapped in act(...).\nweb test: \nweb test: act(() => {\nweb test: });\n");
        }
        t.push_str("web test:  ✓ tests/focus-ring.test.ts (2 tests) 8ms\nweb test:  Test Files  104 passed (104)\nweb test:       Tests  904 passed (904)\nweb test: \nweb test: Done\n");
        t
    }

    #[test]
    fn the_excerpt_of_a_mixed_battery_shows_the_failure_and_the_end() {
        let out = real_battery_output();
        assert!(out.len() > 4000);
        let ex = excerpt(&out, 4000);
        assert!(ex.len() <= 4000, "{}", ex.len());
        assert!(ex.contains("--- FAIL: TestTelemetry (4.44s)"), "{ex}");
        assert!(ex.contains("new group: 0 alerts, want 1"));
        assert!(ex.contains("FAIL\tgithub.com/x/backend/internal/telemetry"));
        assert!(ex.contains("omitida"));
        assert!(ex.ends_with("web test: Done"), "the end is shown too");
        assert!(
            !ex.contains("== go test"),
            "it starts at the failure, one line before"
        );
    }

    #[test]
    fn the_excerpt_is_the_end_when_nothing_failed_or_the_output_is_short() {
        assert_eq!(excerpt("a\nb\n", 4000), "a\nb\n");
        let noisy: String = (0..2000).map(|i| format!("line {i} of noise\n")).collect();
        let ex = excerpt(&noisy, 4000);
        assert!(ex.len() <= 4000 && ex.ends_with("line 1999 of noise\n"));
        // A failure near the end fits whole, without a gap.
        let mut near = noisy.clone();
        near.push_str("--- FAIL: TestLate (0.00s)\n    x_test.go:1: late\n");
        let ex = excerpt(&near, 4000);
        assert!(
            ex.starts_with("line 1999 of noise\n--- FAIL: TestLate"),
            "{ex}"
        );
        assert!(!ex.contains("omitida"));
    }

    #[test]
    fn the_digest_never_repeats_a_line_the_tail_already_holds() {
        let mut c = Capture::default();
        let mut text = String::new();
        for i in 0..3000 {
            text.push_str(&format!("--- FAIL: TestNo{i} (0.00s)\n"));
        }
        feed_in_chunks(&mut c, &text);
        let out = c.finish();
        for i in 0..3000 {
            assert!(
                out.matches(&format!("--- FAIL: TestNo{i} (0.00s)\n"))
                    .count()
                    <= 1,
                "TestNo{i} repeated"
            );
        }
        assert!(out.contains("TestNo0 "), "the first failures are kept");
        assert!(out.contains("TestNo2999 "), "the tail is kept");
    }
}
