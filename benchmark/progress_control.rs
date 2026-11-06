//! One-way visual progress controls, sent outside measurements.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressCommand {
    Step(u8),
    Warning,
    Failed,
}
