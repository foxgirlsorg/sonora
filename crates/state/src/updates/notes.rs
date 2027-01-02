/// One line of a release's notes, with its markdown taken off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    Heading(String),
    Item(String),
    Text(String),
}

/// The section of the notes that lists files to fetch by hand, which an update inside the app
/// has no use for.
const SKIPPED: &str = "Downloads";

/// Reads the headings, list items and paragraphs of a release's markdown. Lines of one
/// paragraph or item are joined.
pub(super) fn parse(markdown: &str) -> Vec<Note> {
    let mut notes: Vec<Note> = Vec::new();
    let mut joins = false;
    let mut skipping = false;
    for line in markdown.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            let title = plain(line.trim_start_matches('#').trim());
            skipping = title == SKIPPED;
            joins = false;
            if !skipping {
                notes.push(Note::Heading(title));
            }
            continue;
        }
        if skipping {
            continue;
        }
        if line.is_empty() {
            joins = false;
            continue;
        }
        if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            notes.push(Note::Item(plain(item.trim())));
        } else if let Some(Note::Item(last) | Note::Text(last)) = notes.last_mut()
            && joins
        {
            last.push(' ');
            last.push_str(&plain(line));
        } else {
            notes.push(Note::Text(plain(line)));
        }
        joins = true;
    }
    notes
}

/// Drops bold and code marks and keeps only the words of a link.
fn plain(line: &str) -> String {
    let line = line.replace("**", "").replace('`', "");
    let mut out = String::with_capacity(line.len());
    let mut rest = line.as_str();
    while let Some((before, after)) = rest.split_once('[') {
        let Some((words, target)) = after.split_once("](") else {
            break;
        };
        let Some((_, tail)) = target.split_once(')') else {
            break;
        };
        out.push_str(before);
        out.push_str(words);
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::{Note, parse};

    #[test]
    fn release_markdown_reads_as_headings_items_and_paragraphs() {
        let notes = parse(
            "The edition.\n\n## New\n\n- **Shuffle** works\n  anywhere.\n- See [the FAQ](https://a.b).\n\n## Downloads\n\n- `Setup.exe`\n",
        );
        assert_eq!(
            notes,
            [
                Note::Text("The edition.".into()),
                Note::Heading("New".into()),
                Note::Item("Shuffle works anywhere.".into()),
                Note::Item("See the FAQ.".into()),
            ]
        );
    }
}
