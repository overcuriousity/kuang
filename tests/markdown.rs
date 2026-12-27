#![allow(clippy::unwrap_used)]
use std::time::{Duration, Instant};

use kuang::web::markdown::to_html;

fn html(text: &str) -> String {
    to_html(text).into_string()
}

#[test]
fn html_in_a_reply_is_shown_not_run() {
    assert_eq!(html("a <script>x()</script> b"), "<p>a &lt;script&gt;x()&lt;/script&gt; b</p>\n");
    let block = html("<div onclick=\"x()\">\n<img src=x onerror=y>\n</div>");
    assert!(
        block.contains("&lt;div onclick=") && !block.contains("<div onclick") && !block.contains("<img"),
        "{block}"
    );
    let code = html("```html\"><script>\n<b>&amp;</b>\n```");
    assert!(code.contains("&lt;b&gt;&amp;amp;&lt;/b&gt;") && !code.contains("<script"), "{code}");
}

#[test]
fn a_javascript_link_is_not_a_link() {
    for link in [
        "[x](javascript:go)",
        "[x](JaVaScRiPt:go)",
        "[x](<java\tscript:go>)",
        "[x](&#106;avascript:go)",
        "[x](data:text/html,y)",
        "[x](//example.org)",
        "[x](/account)",
        "<javascript:go>",
        "![x](javascript:go)",
        "[x][1]\n\n[1]: javascript:go",
    ] {
        assert!(!html(link).contains("<a"), "{link}: {}", html(link));
    }
}

#[test]
fn a_web_or_mail_link_opens_without_naming_the_page_it_came_from() {
    let link = |url: &str| format!("<p><a href=\"{url}\" rel=\"noopener noreferrer\">x</a></p>\n");
    for url in ["https://example.org/a?b=c", "HTTP://example.org", "mailto:me@example.org"] {
        assert_eq!(html(&format!("[x]({url})")), link(url));
    }
    assert_eq!(html("[x](<https://example.org/\"\\>\\<b\\>>)"), link("https://example.org/&quot;&gt;&lt;b&gt;"));
    assert!(html("[](https://example.org)").contains(">https://example.org</a>"));
}

#[test]
fn an_image_becomes_a_link() {
    let expected = "<p><a href=\"https://example.org/a.png\" rel=\"noopener noreferrer\">a <em>cat</em></a></p>\n";
    assert_eq!(html("![a *cat*](https://example.org/a.png)"), expected);
    let named = html("![](https://example.org/a.png)");
    assert!(named.contains(">https://example.org/a.png</a>") && !named.contains("<img"), "{named}");
    // A link may not hold another one.
    let nested = html("[![cat](https://example.org/a.png)](https://example.org)");
    assert_eq!(nested.matches("<a ").count(), 1, "{nested}");
}

#[test]
fn a_table_keeps_its_alignment_without_inline_styles() {
    let table = html("| a | b |\n|---|--:|\n| 1 | 2 |\n");
    assert!(table.contains("<th>a</th><th class=\"oc-num\">b</th>"), "{table}");
    assert!(table.contains("<td>1</td><td class=\"oc-num\">2</td>") && !table.contains("style"), "{table}");
}

#[test]
fn an_address_in_angle_brackets_becomes_a_mail_link() {
    let link =
        |to: &str, text: &str| format!("<p><a href=\"mailto:{to}\" rel=\"noopener noreferrer\">{text}</a></p>\n");
    assert_eq!(html("<a@b.c>"), link("a@b.c", "a@b.c"));
    // It names one recipient and nothing else.
    assert_eq!(html("<a?cc=%x&d#e@b.c>"), link("a%3Fcc=%25x%26d%23e@b.c", "a?cc=%x&amp;d#e@b.c"));
}

#[test]
fn headings_in_a_reply_stay_below_those_of_the_page() {
    assert_eq!(html("# a\n\n###### b"), "<h3>a</h3>\n<h6>b</h6>\n");
}

#[test]
fn a_code_block_can_be_copied_in_full() {
    let code = html("```sh\nls -l \"a\"\n```");
    assert!(code.contains("<code>ls -l \"a\"\n</code>"), "{code}");
    assert!(
        code.contains("aria-label=\"Copy code\"") && code.contains("data-oc-copy=\"ls -l &#34;a&#34;\n\""),
        "{code}"
    );
}

#[test]
fn hostile_input_is_rendered_soon_and_within_bounds() {
    let many = |piece: &str, bytes: usize| piece.repeat(bytes / piece.len());
    let rows = many("|", 20_000);
    let table = format!("{rows}\n{}\n{}", many("|-", 40_000), many("a\n", 100_000));
    let references = format!("[a]: https://example.org/{}\n\n{}", many("b", 100_000), many("[a] ", 100_000));
    let depth: String = (0..700).map(|n| format!("{}- a\n", "  ".repeat(n))).collect();
    let inputs = [
        ("quotes", many(">", 200_000)),
        ("quoted lines", many(&format!("{}a\n", many("> ", 400)), 200_000)),
        ("lists in one line", many("- ", 200_000)),
        ("nested lists", depth),
        ("brackets", many("[", 200_000)),
        ("images", many("![", 200_000)),
        ("closed links", many("[a](", 200_000)),
        ("emphasis", many("*a_ ", 200_000)),
        ("stars", many("*", 200_000)),
        ("nested emphasis", format!("{}a{}", many("*a **a ", 100_000), many(" a** a*", 100_000))),
        ("ticks", (1..600).map(|n| format!("{} ", "`".repeat(n))).collect()),
        ("comments", many("<!-- ", 200_000)),
        ("tags", many("<a ", 200_000)),
        ("table", table),
        ("references", references),
        ("far too long", many("word ", 5_000_000)),
    ];
    for (name, input) in inputs {
        let started = Instant::now();
        // A small stack, so that recursion of any kind shows.
        let task = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || html(&input).len()).unwrap();
        let length = task.join().unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "{name} took {took:?}");
        assert!(length < 12_000_000, "{name} gave {length} bytes");
        println!("{name}: {took:?}, {length} bytes");
    }
}

#[test]
fn a_reply_nested_beyond_reason_is_shown_as_plain_text() {
    let page = html(&format!("{} <b>", ">".repeat(5000)));
    assert!(page.starts_with("<p class=\"kg-text\">&gt;&gt;") && page.ends_with("&lt;b&gt;</p>"), "{page}");
}
