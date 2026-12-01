#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockId {
    pub session: String,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Muted,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Plain {
        label: Option<String>,
        text: String,
        tone: Tone,
    },
    Markdown(String),
    Disclosure {
        title: String,
        text: String,
        tone: Tone,
        open: bool,
    },
}

impl Content {
    pub(crate) fn default_open(&self) -> bool {
        match self {
            Self::Disclosure { open, .. } => *open,
            _ => true,
        }
    }

    pub fn first_code(&self) -> Option<String> {
        match self {
            Self::Markdown(source) => crate::markdown::first_code(source),
            _ => None,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Self::Plain { text, .. } | Self::Markdown(text) | Self::Disclosure { text, .. } => text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: BlockId,
    pub revision: u64,
    pub content: Content,
}
