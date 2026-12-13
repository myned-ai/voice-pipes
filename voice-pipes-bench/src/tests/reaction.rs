use super::*;
use voice_pipes::text::TextProcessorError;

const MONTHS: &str = "January, February, March, April, May, June, July, August, \
                      September, October, November, December.";

fn case(heard: &str, reply: &str) -> ReactionCase {
    ReactionCase {
        unheard: unheard_part(heard, "January, February, March, April,", Some(MONTHS)),
        heard: heard.into(),
        reply: reply.into(),
        ..Default::default()
    }
}

#[test]
fn each_reaction_is_told_from_the_words() {
    let heard = "January, February, March, April,";
    for (reply, want) in [
        ("", InterruptReaction::Silent),
        (
            "Of course. January, February, March, April, May.",
            InterruptReaction::Repeated,
        ),
        (
            "No problem! May, June, July, August, September.",
            InterruptReaction::Continued,
        ),
        ("The capital is Paris.", InterruptReaction::Dropped),
        (
            "Shall I go on after February or start from April?",
            InterruptReaction::Unclear,
        ),
    ] {
        assert_eq!(classify(&case(heard, reply)), want, "{reply:?}");
    }
}

#[test]
fn an_answer_counts_only_without_the_old_reply() {
    let mut c = case("January, February, March,", "It is Paris.");
    c.answer = vec!["paris".into()];
    assert_eq!(classify(&c), InterruptReaction::Answered);
    c.reply = "It is Paris. April, May, June, July.".into();
    assert_eq!(classify(&c), InterruptReaction::Continued);
    c.reply = "It is Rome.".into();
    assert_eq!(classify(&c), InterruptReaction::Dropped);
}

#[test]
fn common_small_words_are_not_a_repeat() {
    let c = ReactionCase {
        heard: "And then it was the end of the day on the mountain".into(),
        reply: "It was the best of the day so far".into(),
        ..Default::default()
    };
    assert_eq!(classify(&c), InterruptReaction::Dropped);
}

#[test]
fn the_unheard_part_starts_where_the_caller_stopped_hearing() {
    assert_eq!(
        unheard_part("January, February", "January, February, March", None),
        "march"
    );
    assert_eq!(
        unheard_part(
            "January, February",
            "January, February, March",
            Some(MONTHS)
        ),
        "march april may june july august september october november december"
    );
    // The agent strayed from the script: fall back to what it said.
    assert_eq!(
        unheard_part("Sure, one, two", "Sure, one, two, three", Some(MONTHS)),
        "three"
    );
    assert_eq!(unheard_part("", "January", None), "january");
}

#[test]
fn a_verdict_names_exactly_one_label() {
    assert_eq!(
        parse_verdict("**Continued**."),
        Some(InterruptReaction::Continued)
    );
    assert_eq!(parse_verdict("repeated or continued"), None);
    assert_eq!(parse_verdict("I cannot say"), None);
}

struct FakeModel(Duration);

#[async_trait]
impl TextProcessor for FakeModel {
    fn name(&self) -> &'static str {
        "fake"
    }

    async fn process(&self, input: &str) -> Result<String, TextProcessorError> {
        assert!(
            input.contains("go on, please"),
            "the caller's words: {input}"
        );
        tokio::time::sleep(self.0).await;
        Ok("continued".into())
    }
}

#[tokio::test(start_paused = true)]
async fn the_judge_asks_the_model_and_does_not_wait_for_ever() {
    let judge =
        |delay| LlmReactionJudge::new(Arc::new(move || Ok(Box::new(FakeModel(delay)) as _)));
    let mut c = case("January, February", "Where were we?");
    c.caller = "go on, please".into();
    let quick = judge(Duration::ZERO).judge(&c).await;
    assert_eq!(quick.unwrap(), InterruptReaction::Continued);
    let slow = judge(Duration::from_secs(3600)).judge(&c).await;
    assert!(slow.unwrap_err().to_string().contains("timed out"));
}
