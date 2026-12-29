//! Two texts compared line by line.

use oc_kit::ui::Html;

use super::turn::visible;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Both,
    Old,
    New,
}

/// All lines of both texts, those of only one of them with a sign before them. Hidden characters are shown.
pub(super) fn compared(old: &str, new: &str) -> Html {
    let line = |(side, line): (Side, &str)| {
        let line = visible(line);
        match side {
            Side::Both => format!("  {line}\n"),
            Side::Old => format!("<del>- {line}\n</del>"),
            Side::New => format!("<ins>+ {line}\n</ins>"),
        }
    };
    Html::raw(lines(old, new).into_iter().map(line).collect::<String>())
}

/// With as many lines in common as possible. The table for that is no problem, because the texts are short.
fn lines<'a>(old: &'a str, new: &'a str) -> Vec<(Side, &'a str)> {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    // How many lines the rests from here on have in common.
    let mut common = vec![vec![0_u32; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] =
                if old[i] == new[j] { common[i + 1][j + 1] + 1 } else { common[i + 1][j].max(common[i][j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut lines = Vec::with_capacity(old.len() + new.len());
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            lines.push((Side::Both, old[i]));
            (i, j) = (i + 1, j + 1);
        } else if j == new.len() || i < old.len() && common[i + 1][j] >= common[i][j + 1] {
            lines.push((Side::Old, old[i]));
            i += 1;
        } else {
            lines.push((Side::New, new[j]));
            j += 1;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signs(old: &str, new: &str) -> String {
        let sign = |(side, line): (Side, &str)| match side {
            Side::Both => format!(" {line}"),
            Side::Old => format!("-{line}"),
            Side::New => format!("+{line}"),
        };
        lines(old, new).into_iter().map(sign).collect::<Vec<_>>().join(",")
    }

    #[test]
    fn only_lines_that_differ_have_a_sign() {
        assert_eq!(signs("a\nb\nc", "a\nx\nc"), " a,-b,+x, c");
        assert_eq!(signs("a\nb", "b\na"), "-a, b,+a");
        assert_eq!(signs("", "a"), "+a");
        assert_eq!(signs("a\na", "a"), " a,-a");
        assert_eq!(signs("a", "a"), " a");
    }

    #[test]
    fn lines_are_escaped_and_show_what_is_hidden() {
        let html = compared("<b>", "a\u{200b}").as_str().to_owned();
        assert_eq!(html, "<del>- &lt;b&gt;\n</del><ins>+ a<mark class=\"kg-unseen\">U+200B</mark>\n</ins>");
    }
}
