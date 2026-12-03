//! Qwen 3, against a reference, on the real weights.
//!
//! Needs `Qwen3-0.6B-Q8_0.gguf` (Qwen's own GGUF release), named by
//! `HV2_INFER_QWEN3`; without it every test here prints `skipping:` and
//! passes, which is a pass that proves nothing and says so. CI has no model.
//!
//! The token ids are what the reference tokeniser produces for each string,
//! taken from `llm.asm`'s `--print-tokens` (whose own tokeniser is checked
//! against the Hugging Face one). They were chosen for the rules that differ
//! between families or that this crate once got wrong: single digits, the
//! space before a number, runs of spaces, punctuation, and letters outside
//! ASCII.

use hv2_infer::{ask, Model, Runner, Session};

fn model() -> Option<Model> {
    let Some(path) = std::env::var_os("HV2_INFER_QWEN3") else {
        eprintln!("skipping: HV2_INFER_QWEN3 does not name a Qwen3 GGUF");
        return None;
    };
    Some(Model::load(path).expect("the Qwen3 model loads"))
}

#[test]
fn qwen3_tokenises_as_the_reference_does() {
    let Some(model) = model() else { return };
    let cases: [(&str, &[u32]); 5] = [
        ("The capital of France is", &[785, 6722, 315, 9625, 374]),
        (
            "In 2026, there were 12345 cars.",
            &[
                641, 220, 17, 15, 17, 21, 11, 1052, 1033, 220, 16, 17, 18, 19, 20, 9331, 13,
            ],
        ),
        (
            "it's   spaced    out!",
            &[275, 594, 256, 63828, 262, 700, 0],
        ),
        (
            "naïve café — 42 things",
            &[3376, 37572, 586, 51950, 1959, 220, 19, 17, 2513],
        ),
        (
            "Hello,world!!  x  42",
            &[9707, 11, 14615, 2928, 220, 856, 220, 220, 19, 17],
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(model.tokenizer.encode(text), expected, "{text:?}");
    }
}

#[test]
fn qwen3_answers_and_stops() {
    let Some(model) = model() else { return };
    assert_eq!(model.architecture, "qwen3");
    assert_eq!(model.shape.head_dim, 128, "read from the file, not derived");
    let mut runner = Runner::new(&model, 1);
    let mut session = Session::open(&model);
    let answer = ask(
        &mut runner,
        &mut session,
        "What is the capital of France?",
        32,
    )
    .unwrap();
    assert!(answer.contains("Paris"), "{answer:?}");
    // It stopped at the end of its turn rather than running to the limit.
    assert!(session.len() < 29 + 32, "{} positions", session.len());
}
