/// Options for extracting an archive, set from `Cli` flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractPrefs {
    pub strip_top_level_dir: bool,
    pub output_mode: OutputModes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputModes {
    Auto,
    Prompt,
    Manual,
}

impl Default for ExtractPrefs {
    fn default() -> Self {
        Self {
            strip_top_level_dir: true,
            output_mode: OutputModes::Prompt,
        }
    }
}
