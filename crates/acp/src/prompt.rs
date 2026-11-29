//! User input for `session/prompt` and active-turn steering. The driver emits
//! these commands without input so that input bytes never enter driver state
//! or workflow history; the sender supplies text blocks when it encodes the
//! frame for delivery.

use super::*;

fn text_block(text: &str) -> Value {
    json!({"type":"text","text":text})
}

fn encoded_len(value: &Value) -> u64 {
    serde_json::to_vec(value)
        .expect("JSON values always serialize")
        .len() as u64
}

/// Encoded size of one text input block, including JSON escapes.
pub fn input_block_bytes(text: &str) -> u64 {
    encoded_len(&text_block(text))
}

impl AcpCommand {
    /// Whether delivery supplies user input (prompt and steering commands).
    pub fn takes_input(&self) -> bool {
        matches!(
            self.frame["method"].as_str(),
            Some(method) if method == AcpMethod::Prompt.as_str() || method == steering::STEERING_METHOD
        )
    }

    /// Encode the frame for delivery. Prompt and steering commands take their
    /// text input blocks in order; every other command takes none.
    pub fn encode(&self, input: &[String]) -> Result<Vec<u8>, AcpError> {
        if !self.takes_input() {
            if !input.is_empty() {
                return Err(AcpError::Input);
            }
            return serde_json::to_vec(&self.frame).map_err(|e| AcpError::Frame(e.to_string()));
        }
        let mut frame = self.frame.clone();
        frame["params"]["prompt"] = input.iter().map(|text| text_block(text)).collect();
        serde_json::to_vec(&frame).map_err(|e| AcpError::Frame(e.to_string()))
    }
}

/// Bytes left for input blocks in one encoded prompt or steering frame,
/// counting JSON escapes and array separators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptBudget {
    remaining: u64,
    max_note_bytes: u64,
    blocks: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NoteFit {
    Included,
    /// The note fits alone but not with this prompt; a later prompt can carry it.
    Deferred,
    /// The note can never fit a prompt under this limit.
    Undeliverable,
}

impl PromptBudget {
    /// `limit` is the largest frame the transport delivers.
    pub fn new(command: &AcpCommand, limit: u64) -> Self {
        let mut frame = command.frame.clone();
        frame["params"]["prompt"] = json!([]);
        let remaining = limit.saturating_sub(encoded_len(&frame));
        // Each explicit prompt has at least one input block. An individually
        // deliverable note must coexist with at least the smallest such block
        // and an array separator.
        let minimum_input = input_block_bytes("x");
        Self {
            remaining,
            max_note_bytes: remaining.saturating_sub(minimum_input + 1),
            blocks: 0,
        }
    }

    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    pub fn max_note_bytes(&self) -> u64 {
        self.max_note_bytes
    }

    fn charge(&self, block_bytes: u64) -> u64 {
        block_bytes + u64::from(self.blocks != 0)
    }

    /// Charge one explicit input block, saturating when it does not fit.
    pub fn reserve_input(&mut self, block_bytes: u64) {
        self.remaining = self.remaining.saturating_sub(self.charge(block_bytes));
        self.blocks += 1;
    }

    /// Charge one explicit input block only if it fits.
    pub fn try_reserve_input(&mut self, block_bytes: u64) -> bool {
        let Some(rest) = self.remaining.checked_sub(self.charge(block_bytes)) else {
            return false;
        };
        self.remaining = rest;
        self.blocks += 1;
        true
    }

    /// Fit one note placed before the explicit input. `None` means the note
    /// was already known to exceed [`Self::max_note_bytes`].
    pub fn fit_note(&mut self, block_bytes: Option<u64>) -> NoteFit {
        let Some(size) = block_bytes.filter(|size| *size <= self.max_note_bytes) else {
            return NoteFit::Undeliverable;
        };
        match self.remaining.checked_sub(size + 1) {
            Some(rest) => {
                self.remaining = rest;
                NoteFit::Included
            }
            None => NoteFit::Deferred,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_prompt() -> AcpCommand {
        let mut driver = crate::tests::ready();
        driver.prompt().unwrap()
    }

    #[test]
    fn note_budget_matches_the_encoded_frame_with_escaped_utf8_and_preserves_the_input() {
        let command = ready_prompt();
        let input = "explicit assignment".to_owned();
        let note = "€\n\"agent\"".to_owned();
        let exact = command
            .encode(&[note.clone(), input.clone()])
            .unwrap()
            .len() as u64;
        let mut full = PromptBudget::new(&command, exact - 1);
        full.reserve_input(input_block_bytes(&input));
        assert_eq!(
            full.fit_note(Some(input_block_bytes(&note))),
            NoteFit::Deferred
        );
        let mut room = PromptBudget::new(&command, exact);
        room.reserve_input(input_block_bytes(&input));
        assert_eq!(room.fit_note(Some(exact)), NoteFit::Undeliverable);
        assert_eq!(
            room.fit_note(Some(input_block_bytes(&note))),
            NoteFit::Included
        );
        assert_eq!(room.remaining(), 0);
    }

    #[test]
    fn steering_input_is_charged_with_separators_and_refused_when_it_overflows() {
        let mut driver = crate::tests::steerable();
        driver.prompt().unwrap();
        let (_, command) = driver.steer().unwrap();
        let input = ["first".to_owned(), "second".to_owned()];
        let exact = command.encode(&input).unwrap().len() as u64;
        let mut budget = PromptBudget::new(&command, exact);
        assert!(budget.try_reserve_input(input_block_bytes(&input[0])));
        assert!(budget.try_reserve_input(input_block_bytes(&input[1])));
        assert_eq!(budget.remaining(), 0);
        let mut short = PromptBudget::new(&command, exact - 1);
        assert!(short.try_reserve_input(input_block_bytes(&input[0])));
        assert!(!short.try_reserve_input(input_block_bytes(&input[1])));
    }

    #[test]
    fn only_input_commands_accept_text_blocks() {
        let command = ready_prompt();
        let frame: Value =
            serde_json::from_slice(&command.encode(&["hello".into()]).unwrap()).unwrap();
        assert_eq!(
            frame["params"]["prompt"],
            json!([{"type":"text","text":"hello"}])
        );
        assert_eq!(frame["params"]["sessionId"], "s");
        let mut driver = AcpDriver::default();
        let initialize = driver.initialize().unwrap();
        assert!(!initialize.takes_input());
        assert_eq!(initialize.encode(&["x".into()]), Err(AcpError::Input));
        assert_eq!(
            initialize.encode(&[]).unwrap(),
            serde_json::to_vec(&initialize.frame).unwrap()
        );
    }
}
