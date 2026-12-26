#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AskImage {
    pub name: String,
    pub bytes: Vec<u8>,
}
