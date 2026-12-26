#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::store::RunStatus;
use serde_json::json;
use support::compaction::{all, conversation, engine, is_summary, long, prompt, turn};
use support::engine::calls;
use support::model_server::Reply;

#[tokio::test]
async fn a_long_conversation_is_summarised_and_its_originals_kept() {
    let f = engine(1000).await;
    turn(&f, &long("My cat is called Tom.", 400), "Noted.").await;
    turn(&f, &long("And my dog Rex.", 400), "Noted too.").await;
    f.server.reply(Reply::Text("- Cat: Tom".into()));
    f.server.reply(Reply::Text("Tom.".into()));

    let run = f.ask(&long("What is my cat called?", 200)).await;

    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(run.rounds, 2);
    assert_eq!(f.steps(&run).await, ["compaction done", "model done"]);
    let requests = f.server.requests();
    let [.., summary, answer] = &requests[..] else { panic!() };
    assert!(is_summary(summary));
    let said = prompt(summary);
    assert!(
        said.contains("[NEW MESSAGES]\nUSER: My cat is called Tom.") && said.contains("\nASSISTANT: Noted."),
        "{said}"
    );
    assert!(!said.contains("Rex") && !said.contains("[PRIOR SUMMARY]"), "{said}");
    let messages = answer["messages"].as_array().unwrap();
    assert!(messages[0]["content"].as_str().unwrap().contains("# Summary of the earlier conversation\n\n- Cat: Tom"));
    assert!(messages[1]["content"].as_str().unwrap().starts_with("And my dog Rex."));
    assert_eq!(messages.len(), 4);
    let archived: Vec<_> = all(&f).await.into_iter().map(|(text, archived)| (text.len() > 1200, archived)).collect();
    assert_eq!(archived, [(true, true), (false, true), (true, false), (false, false), (false, false), (false, false)]);
}

#[tokio::test]
async fn a_call_and_its_result_are_never_separated() {
    let mut cuts = Vec::new();
    for keep in 0..=8 {
        let mut f = engine(100_000).await;
        std::fs::write(f.place.workspace.join("a.txt"), long("The file.", 300)).unwrap();
        turn(&f, &long("Hello.", 300), "Hello to you.").await;
        f.server.reply(calls(&[("read_file", json!({"path": "a.txt"})), ("read_file", json!({"path": "a.txt"}))]));
        turn(&f, "Read it twice.", "Read.").await;
        f.restart(|s| {
            s.context.keep_recent = keep;
            s.backends[0].context_size -= 99_500;
        });
        if keep < 7 {
            f.server.reply(Reply::Text("- A summary".into()));
        }

        // The stand-in server refuses a request with a call or a result on its own.
        turn(&f, "Still there?", "Yes.").await;

        cuts.push(all(&f).await.iter().filter(|(_, archived)| *archived).count());
    }
    // Three to five would cut the second turn next to its calls or between their results.
    assert_eq!(cuts, [7, 7, 2, 2, 2, 2, 2, 0, 0]);
}

#[tokio::test]
async fn a_second_summary_includes_the_first() {
    let f = engine(1000).await;
    turn(&f, &long("My cat is called Tom.", 400), "Noted.").await;
    turn(&f, &long("And my dog Rex.", 400), "Noted too.").await;
    f.server.reply(Reply::Text("- Cat: Tom".into()));
    turn(&f, &long("And my bird Kim.", 400), "Noted as well.").await;
    f.server.reply(Reply::Text("- Cat: Tom\n- Dog: Rex".into()));

    turn(&f, &long("Who is Rex?", 400), "Your dog.").await;

    let requests = f.server.requests();
    let summaries: Vec<&str> = requests.iter().filter(|r| is_summary(r)).map(prompt).collect();
    assert_eq!(summaries.len(), 2);
    assert!(summaries[1].contains("[PRIOR SUMMARY]\n- Cat: Tom\n\n[NEW MESSAGES]\nUSER: And my dog Rex."));
    let now = conversation(&f).await;
    assert_eq!(now.summary.unwrap().content, "- Cat: Tom\n- Dog: Rex");
    let kept: Vec<_> = sqlx::query_as::<_, (String, bool)>("SELECT content, active FROM summaries ORDER BY id")
        .fetch_all(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(kept, [("- Cat: Tom".to_owned(), false), ("- Cat: Tom\n- Dog: Rex".to_owned(), true)]);
}

#[tokio::test]
async fn a_failed_summary_does_not_stop_the_reply() {
    let f = engine(1000).await;
    turn(&f, &long("My cat is called Tom.", 400), "Noted.").await;
    turn(&f, &long("And my dog Rex.", 400), "Noted too.").await;
    f.server.reply(Reply::Status(500, "{}".into()));
    f.server.reply(calls(&[("read_file", json!({"path": "nothing.txt"}))]));
    f.server.reply(Reply::Text("Your dog.".into()));

    let run = f.ask(&long("Who is Rex?", 200)).await;

    assert_eq!(run.status, RunStatus::Done);
    // Not tried again before the second model call.
    assert_eq!(f.steps(&run).await, ["compaction failed", "model done", "tool failed", "model done"]);
    assert_eq!(f.last(&run).await.content, "Your dog.");
    assert!(conversation(&f).await.summary.is_none());
    assert!(all(&f).await.iter().all(|(_, archived)| !archived));
}
