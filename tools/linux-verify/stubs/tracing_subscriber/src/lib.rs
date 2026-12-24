//! Minimal offline stand-in for `tracing-subscriber` (only what main.rs uses).
pub struct EnvFilter;
impl EnvFilter {
    pub fn try_from_env(_k: &str) -> Result<Self, ()> { Ok(Self) }
    pub fn try_from_default_env() -> Result<Self, ()> { Ok(Self) }
    pub fn from_default_env() -> Self { Self }
    pub fn new(_s: &str) -> Self { Self }
}
pub struct Fmt;
pub fn fmt() -> Fmt { Fmt }
impl Fmt {
    pub fn with_env_filter(self, _f: EnvFilter) -> Self { self }
    pub fn with_ansi(self, _b: bool) -> Self { self }
    pub fn json(self) -> Self { self }
    pub fn with_current_span(self, _b: bool) -> Self { self }
    pub fn with_writer<W>(self, _w: W) -> Self { self }
    pub fn init(self) {}
}
