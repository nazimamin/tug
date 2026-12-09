//! A stack of flags, one for each level of a JSON body's nesting, for the byte
//! scanners that keep the proxy's container stacks.

/// Levels held without a heap allocation.
const INLINE_WORDS: usize = 4;
const WORD: usize = u64::BITS as usize;

/// A stack of bits. The first 256 levels live in the value itself, so a body
/// nested as deeply as any real request walks with no allocation. A deeper,
/// hostile body spills one bit per further level to the heap: the scanners
/// stop reading at a bound of their own, so that spill is bounded too.
#[derive(Debug, Default)]
pub(crate) struct BitStack {
    inline: [u64; INLINE_WORDS],
    spill: Vec<u64>,
    len: usize,
}

impl BitStack {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn push(&mut self, bit: bool) {
        let (word, offset) = (self.len / WORD, self.len % WORD);
        if word
            .checked_sub(INLINE_WORDS)
            .is_some_and(|spilled| spilled >= self.spill.len())
        {
            self.spill.push(0);
        }
        self.len += 1;
        self.set(word, offset, bit);
    }

    /// Removes the top bit, leaving an empty stack unchanged.
    pub(crate) fn pop(&mut self) {
        self.len = self.len.saturating_sub(1);
    }

    /// The top bit, or `None` when the stack is empty.
    pub(crate) fn top(&self) -> Option<bool> {
        let at = self.len.checked_sub(1)?;
        self.get(at)
    }

    /// The bit at `at` from the bottom.
    pub(crate) fn get(&self, at: usize) -> Option<bool> {
        if at >= self.len {
            return None;
        }
        let (word, offset) = (at / WORD, at % WORD);
        let bits = match word.checked_sub(INLINE_WORDS) {
            None => self.inline.get(word),
            Some(spilled) => self.spill.get(spilled),
        };
        bits.map(|bits| bits >> offset & 1 == 1)
    }

    /// Replaces the top bit. Does nothing on an empty stack.
    pub(crate) fn set_top(&mut self, bit: bool) {
        if let Some(at) = self.len.checked_sub(1) {
            self.set(at / WORD, at % WORD, bit);
        }
    }

    fn set(&mut self, word: usize, offset: usize, bit: bool) {
        let bits = match word.checked_sub(INLINE_WORDS) {
            None => self.inline.get_mut(word),
            Some(spilled) => self.spill.get_mut(spilled),
        };
        if let Some(bits) = bits {
            *bits = (*bits & !(1 << offset)) | (u64::from(bit) << offset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deep_stack_keeps_every_bit_past_the_inline_words() {
        let mut stack = BitStack::default();
        let pattern = |level: usize| level.is_multiple_of(3) || level % 7 == 1;
        for level in 0..1_000 {
            stack.push(pattern(level));
        }
        assert_eq!(stack.len(), 1_000);
        for level in (0..1_000).rev() {
            assert_eq!(stack.top(), Some(pattern(level)), "level {level}");
            stack.pop();
        }
        assert_eq!(stack.top(), None);
        stack.pop();
        assert_eq!(stack.len(), 0);
    }

    #[test]
    fn going_up_and_down_across_a_word_boundary_does_not_grow_the_spill() {
        let mut stack = BitStack::default();
        for _ in 0..INLINE_WORDS * WORD {
            stack.push(false);
        }
        for _ in 0..100 {
            stack.push(true);
            stack.pop();
        }
        assert_eq!(stack.spill.len(), 1);
    }

    #[test]
    fn set_top_changes_the_top_bit_alone() {
        let mut stack = BitStack::default();
        stack.push(true);
        stack.push(false);
        stack.set_top(true);
        assert_eq!(stack.get(0), Some(true));
        assert_eq!(stack.get(1), Some(true));
        stack.set_top(false);
        assert_eq!(stack.top(), Some(false));
        assert_eq!(stack.get(0), Some(true));
    }
}
