pub mod inflate;
pub mod joaat;

#[derive(Debug)]
pub enum CodecError {
    UnexpectedEof(&'static str),
    InvalidFormat(String),
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnexpectedEof(context) => write!(f, "unexpected end of {context}"),
            Self::InvalidFormat(message) => f.write_str(message),
        }
    }
}
