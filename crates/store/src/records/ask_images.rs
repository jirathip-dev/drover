#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskImage {
    pub name: String,
    pub bytes: Vec<u8>,
}
