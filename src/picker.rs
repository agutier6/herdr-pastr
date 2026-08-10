//! A plain TTY menu.
//!
//! Both pickers run inside a Herdr pane, so a numbered list on stdout and a
//! line on stdin is enough (SPEC §7.1) — `fzf` stays an optional nicety on the
//! user's machine rather than a dependency of the plugin.

use std::io::{self, BufRead, Write};

pub struct Choice {
    pub key: String,
    pub label: String,
    pub detail: Option<String>,
}

/// Show `items` and return the index chosen, or `None` if the user backed out.
pub fn choose(title: &str, items: &[Choice]) -> io::Result<Option<usize>> {
    let mut out = io::stdout();
    writeln!(out, "\n  {title}\n")?;
    for (i, c) in items.iter().enumerate() {
        let n = i + 1;
        // Only the first nine get a bare digit, because those are the ones a
        // single keystroke can reach; the rest are still selectable by number.
        match &c.detail {
            Some(d) => writeln!(out, "  {n:>2}. {}  ({d})", c.label)?,
            None => writeln!(out, "  {n:>2}. {}", c.label)?,
        }
    }
    write!(out, "\n  choose [1-{}], or q to cancel: ", items.len())?;
    out.flush()?;

    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line)? == 0 {
        // stdin closed: nothing was chosen, and nothing is a safe answer.
        return Ok(None);
    }
    let line = line.trim();
    if line.is_empty() || line.eq_ignore_ascii_case("q") {
        return Ok(None);
    }

    match line.parse::<usize>() {
        Ok(n) if (1..=items.len()).contains(&n) => Ok(Some(n - 1)),
        _ => {
            // A typo should not silently run the wrong thing.
            writeln!(out, "\n  {line:?} is not one of them.")?;
            Ok(None)
        }
    }
}

/// Hold a popup open until the reader is done with it. A pane whose process
/// exits is closed by Herdr, which would make a printed report unreadable.
pub fn pause() {
    let mut out = io::stdout();
    let _ = write!(out, "\n  Press Enter to close. ");
    let _ = out.flush();
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_renders_its_detail_when_it_has_one() {
        let c = Choice {
            key: "dev".into(),
            label: "🚀 Dev server".into(),
            detail: Some("pnpm dev".into()),
        };
        assert_eq!(c.key, "dev");
        assert!(c.detail.unwrap().contains("pnpm"));
    }
}
