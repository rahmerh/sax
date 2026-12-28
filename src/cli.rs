use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::builder::{IntoResettable, Resettable, StyledStr};
use clap::{ArgGroup, CommandFactory, Parser};
use itertools::Itertools;
use thiserror::Error;

use crate::archive::{ArchiveError, create_archive_with_progress};
use crate::extract::{ExtractError, extract_archive_with_progress};
use crate::prefs::{ExtractPrefs, OutputModes};
use crate::progress::TerminalProgress;
use crate::util::fs::{archive_stem, is_archive};
use crate::util::prompt::{Prompt, PromptError, Prompter};

struct HelpTemplate;

impl IntoResettable<StyledStr> for HelpTemplate {
    fn into_resettable(self) -> Resettable<StyledStr> {
        color_print::cstr!(
            "\
<bold>{name}</bold> {version}
{about}

{usage-heading}
{tab}{usage}

{all-args}{after-help}
"
        )
        .into_resettable()
    }
}

#[derive(Debug, Parser)]
#[command(
    name = Cli::SAX,
    version,
    about = "Smart archiving and extracting utility",
    after_help = Cli::SUPPORTED_ARCHIVE_FORMATS,
    help_template = HelpTemplate,
    group(ArgGroup::new("strip_group").args(["strip", "no_strip"])),
    group(ArgGroup::new("output_mode_group").args(["auto", "prompt", "manual"]))
)]
pub struct Cli {
    /// When extracting, drop a single top-level directory the archive wraps everything in (default).
    #[arg(long)]
    strip: bool,

    /// When extracting, keep the archive's top-level directory.
    #[arg(long)]
    no_strip: bool,

    /// Extract into a directory beside the archive, named after it.
    #[arg(long)]
    auto: bool,

    /// Extract into the 2nd path, or ask where when there is none (default).
    #[arg(long)]
    prompt: bool,

    /// Extract only into the 2nd path; never ask.
    #[arg(long)]
    manual: bool,

    /// Paths to extract from or archive to.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

#[derive(Debug, Error)]
pub enum AppError {
    #[error("{path} is not a supported archive name")]
    UnsupportedArchiveName { path: PathBuf },
    #[error("{path} is not a folder")]
    NotFolder { path: PathBuf },
    #[error("{path} does not exist")]
    InputDoesNotExist { path: PathBuf },
    #[error("archive already exists: {path}")]
    ArchiveAlreadyExists { path: PathBuf },
    #[error("{0}")]
    InvalidArgs(String),
    #[error("could not extract archive {archive} to {out}: {source}")]
    Extract {
        archive: PathBuf,
        out: PathBuf,
        #[source]
        source: ExtractError,
    },
    #[error("could not create archive {out}: {source}")]
    Archive {
        out: PathBuf,
        #[source]
        source: ArchiveError,
    },
    #[error(transparent)]
    Prompt(#[from] PromptError),
    #[error("could not print help: {0}")]
    Help(#[source] io::Error),
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Extract {
        archive: PathBuf,
        out: PathBuf,
    },
    Create {
        inputs: Vec<PathBuf>,
        archive: PathBuf,
    },
}

impl Cli {
    pub const SAX: &str = "sax";
    pub const SUPPORTED_ARCHIVE_FORMATS: &str = "Supported archive formats: zip, tar, tar.gz/tgz, tar.xz/txz, tar.bz2/tbz2, tar.zst/tzst, 7z, rar.";

    pub fn run(&self) -> Result<(), AppError> {
        if self.paths.is_empty() {
            Self::print_help(&mut io::stdout())?;
            return Ok(());
        }

        let extract_prefs = self.extract_prefs();
        let prompt = Prompter;
        let action = parse_action(self.paths.clone(), &prompt, &extract_prefs)?;

        match action {
            Action::Extract { archive, out } => {
                let mut progress = TerminalProgress::stderr();
                extract_archive_with_progress(&archive, &out, &extract_prefs, &mut *progress)
                    .map_err(|source| AppError::Extract {
                        archive: archive.to_path_buf(),
                        out: out.to_path_buf(),
                        source,
                    })
            }
            Action::Create { inputs, archive } => {
                let input_paths: Vec<&Path> = inputs.iter().map(|i| i.as_path()).unique().collect();

                let mut progress = TerminalProgress::stderr();
                create_archive_with_progress(input_paths, &archive, &mut *progress).map_err(
                    |source| AppError::Archive {
                        out: archive.to_path_buf(),
                        source,
                    },
                )
            }
        }
    }

    fn print_help(stdout: &mut dyn Write) -> Result<(), AppError> {
        let mut help = Vec::new();
        Self::command()
            .write_help(&mut help)
            .and_then(|()| stdout.write_all(&help))
            .and_then(|()| writeln!(stdout))
            .map_err(AppError::Help)
    }

    /// Flags left out take the defaults in `ExtractPrefs::default`.
    fn extract_prefs(&self) -> ExtractPrefs {
        let defaults = ExtractPrefs::default();
        let strip_top_level_dir = if self.strip {
            true
        } else if self.no_strip {
            false
        } else {
            defaults.strip_top_level_dir
        };
        let output_mode = if self.auto {
            OutputModes::Auto
        } else if self.prompt {
            OutputModes::Prompt
        } else if self.manual {
            OutputModes::Manual
        } else {
            defaults.output_mode
        };
        ExtractPrefs {
            strip_top_level_dir,
            output_mode,
        }
    }
}

fn parse_action(
    paths: Vec<PathBuf>,
    prompt: &dyn Prompt,
    extract_prefs: &ExtractPrefs,
) -> Result<Action, AppError> {
    let Some(first) = paths.first() else {
        return Err(AppError::InvalidArgs(
            "Could not parse arguments".to_string(),
        ));
    };

    if is_archive(first) && first.exists() {
        return parse_extract_action(paths, prompt, extract_prefs);
    }

    if first.exists() {
        return parse_create_action(paths, prompt);
    }

    Err(AppError::InvalidArgs(
        "Cannot infer desired functionality from arguments.".to_string(),
    ))
}

fn parse_extract_action(
    paths: Vec<PathBuf>,
    prompt: &dyn Prompt,
    extract_prefs: &ExtractPrefs,
) -> Result<Action, AppError> {
    let archive = paths[0].clone();

    let out = match extract_prefs.output_mode {
        OutputModes::Auto => {
            if paths.len() != 1 {
                return Err(AppError::InvalidArgs(format!(
                    "Could not extract {}, too many arguments.",
                    archive.display()
                )));
            }

            let invalid_output = || {
                AppError::InvalidArgs(format!(
                    "Could not derive output directory from {}.",
                    archive.display()
                ))
            };

            archive
                .parent()
                .ok_or_else(invalid_output)?
                .join(archive_stem(&archive).ok_or_else(invalid_output)?)
        }
        OutputModes::Prompt => {
            if paths.len() == 1 {
                prompt.path("Where do you want to extract to?")?
            } else if paths.len() == 2 {
                paths[1].clone()
            } else {
                return Err(AppError::InvalidArgs(format!(
                    "Could not extract {}, too many arguments.",
                    archive.display()
                )));
            }
        }
        OutputModes::Manual => {
            if paths.len() > 2 {
                return Err(AppError::InvalidArgs(format!(
                    "Could not extract {}, too many arguments.",
                    archive.display()
                )));
            }

            if paths.len() == 1 {
                return Err(AppError::InvalidArgs(format!(
                    "Could not extract {}, output directory is required.",
                    archive.display()
                )));
            }

            paths[1].clone()
        }
    };

    if out.exists() && !out.is_dir() {
        return Err(AppError::NotFolder { path: out });
    }

    Ok(Action::Extract { archive, out })
}

fn parse_create_action(paths: Vec<PathBuf>, prompt: &dyn Prompt) -> Result<Action, AppError> {
    let last = paths.last().unwrap();

    let (inputs, out) = if !last.exists() && is_archive(last) {
        (paths[..paths.len() - 1].to_vec(), last.to_path_buf())
    } else {
        (
            paths,
            prompt.path("Where do you want to create the archive?")?,
        )
    };

    for input in &inputs {
        if !input.exists() {
            return Err(AppError::InputDoesNotExist {
                path: input.clone(),
            });
        }
    }

    if out.exists() {
        return Err(AppError::ArchiveAlreadyExists { path: out });
    }

    if !is_archive(&out) {
        return Err(AppError::UnsupportedArchiveName { path: out });
    }

    Ok(Action::Create {
        inputs,
        archive: out,
    })
}

#[cfg(test)]
mod tests {
    use crate::{prefs::ExtractPrefs, util::prompt::MockPrompt};

    use super::*;
    use kernal::prelude::*;
    use mockall::predicate::eq;
    use std::fs::File;
    use tempfile::TempDir;

    #[test]
    fn parse_action_should_return_err_when_no_paths_given() {
        // Arrange
        let input = vec![];
        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs::default();

        // Act
        let actual = parse_action(input, &prompt, &prefs);

        // Assert
        assert_that!(actual.unwrap_err().to_string().as_str())
            .is_equal_to("Could not parse arguments");
    }

    #[test]
    fn parse_action_should_return_error_when_multiple_out_paths_given_in_auto_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Auto,
        };

        // Act
        let actual = parse_action(
            vec![
                archive.clone(),
                temp_dir.path().join("out"),
                temp_dir.path().join("extra"),
            ],
            &prompt,
            &prefs,
        );

        // Assert
        let expected = format!(
            "Could not extract {}, too many arguments.",
            archive.display()
        );
        assert_that!(actual.unwrap_err().to_string()).is_equal_to(expected);
    }

    #[test]
    fn auto_mode_refuses_an_output_path() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Auto,
        };

        // Act
        let actual = parse_action(
            vec![archive.clone(), temp_dir.path().join("out")],
            &MockPrompt::new(),
            &prefs,
        );

        // Assert
        let expected = format!(
            "Could not extract {}, too many arguments.",
            archive.display()
        );
        assert_that!(actual.unwrap_err().to_string()).is_equal_to(expected);
    }

    #[test]
    fn an_existing_archive_followed_by_an_archive_name_is_extracted_into_a_directory_of_that_name()
    {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("a.zip");
        File::create(&archive).unwrap();
        let out = temp_dir.path().join("b.zip");

        // Act
        let actual = parse_action(
            vec![archive.clone(), out.clone()],
            &MockPrompt::new(),
            &ExtractPrefs::default(),
        );

        // Assert
        assert_that!(actual)
            .to_value()
            .is_equal_to(Action::Extract { archive, out });
    }

    #[test]
    fn parse_action_should_return_archive_stem_as_output_dir_when_in_auto_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Auto,
        };

        // Act
        let actual = parse_action(vec![archive.clone()], &prompt, &prefs);

        // Assert
        assert_that!(&actual).is_ok();

        let actual_action = actual.unwrap();
        let expected = temp_dir.path().join("input");

        assert_that!(&actual_action).is_equal_to(&Action::Extract {
            archive,
            out: expected,
        });
    }

    #[test]
    fn parse_action_should_return_prompt_error_when_prompt_fails() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let mut prompt = MockPrompt::new();
        prompt
            .expect_path()
            .times(1)
            .returning(|question| Err(PromptError::not_a_terminal(question)));

        // Act
        let actual = parse_action(vec![archive], &prompt, &ExtractPrefs::default());

        // Assert
        let message = actual.unwrap_err().to_string();
        assert_that!(message.as_str()).is_equal_to(
            "could not ask 'Where do you want to extract to?': IO error: not a terminal; \
             pass the path as an argument instead",
        );
    }

    #[test]
    fn parse_action_should_prompt_for_out_dir_when_only_input_given_in_prompt_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let expected_out = temp_dir.path().join("out/");
        let mut prompt = MockPrompt::new();
        prompt.expect_path().times(1).returning({
            let path = expected_out.clone();
            move |_| Ok(path.clone())
        });

        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Prompt,
        };

        // Act
        let actual = parse_action(vec![archive.clone()], &prompt, &prefs);

        // Assert
        assert_that!(&actual).is_ok();

        let actual_action = actual.unwrap();

        assert_that!(&actual_action).is_equal_to(&Action::Extract {
            archive,
            out: expected_out,
        });
    }

    #[test]
    fn parse_action_should_use_last_arg_for_out_dir_when_two_paths_given_in_prompt_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let expected_out = temp_dir.path().join("out/");
        let prompt = MockPrompt::new();

        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Prompt,
        };

        // Act
        let actual = parse_action(vec![archive.clone(), expected_out.clone()], &prompt, &prefs);

        // Assert
        assert_that!(&actual).is_ok();

        let actual_action = actual.unwrap();

        assert_that!(&actual_action).is_equal_to(&Action::Extract {
            archive,
            out: expected_out,
        });
    }

    #[test]
    fn parse_action_should_return_error_when_multiple_out_paths_given_in_prompt_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Prompt,
        };

        // Act
        let actual = parse_action(
            vec![
                archive.clone(),
                temp_dir.path().join("out"),
                temp_dir.path().join("extra"),
            ],
            &prompt,
            &prefs,
        );

        // Assert
        let expected = format!(
            "Could not extract {}, too many arguments.",
            archive.display()
        );
        assert_that!(actual.unwrap_err().to_string()).is_equal_to(expected);
    }

    #[test]
    fn parse_action_should_return_error_when_no_out_dir_given_in_manual_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Manual,
        };

        // Act
        let actual = parse_action(vec![archive.clone()], &prompt, &prefs);

        // Assert
        let expected = format!(
            "Could not extract {}, output directory is required.",
            archive.display()
        );
        assert_that!(actual.unwrap_err().to_string()).is_equal_to(expected);
    }

    #[test]
    fn parse_action_should_return_error_when_multiple_out_paths_given_in_manual_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Manual,
        };

        // Act
        let actual = parse_action(
            vec![
                archive.clone(),
                temp_dir.path().join("out"),
                temp_dir.path().join("extra"),
            ],
            &prompt,
            &prefs,
        );

        // Assert
        let expected = format!(
            "Could not extract {}, too many arguments.",
            archive.display()
        );
        assert_that!(actual.unwrap_err().to_string()).is_equal_to(expected);
    }

    #[test]
    fn parse_action_should_extract_action_when_out_dir_given_in_manual_mode() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let expected_out = temp_dir.path().join("out");

        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Manual,
        };

        // Act
        let actual = parse_action(vec![archive.clone(), expected_out.clone()], &prompt, &prefs);

        // Assert
        assert_that!(&actual).is_ok();

        let actual_action = actual.unwrap();

        assert_that!(&actual_action).is_equal_to(&Action::Extract {
            archive,
            out: expected_out,
        });
    }

    #[test]
    fn parse_action_should_return_error_when_out_dir_is_not_a_dir() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let archive = temp_dir.path().join("input.zip");
        File::create(&archive).unwrap();

        let out = temp_dir.path().join("file.txt");
        File::create(&out).unwrap();

        let prompt = MockPrompt::new();

        let prefs = ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Manual,
        };

        // Act
        let actual = parse_action(vec![archive, out.clone()], &prompt, &prefs);

        // Assert
        assert_that!(&actual).is_err();

        let actual_err = actual.unwrap_err();

        assert!(matches!(actual_err, AppError::NotFolder { path: _ }));
    }

    #[test]
    fn parse_action_should_return_err_when_one_of_the_inputs_doesnt_exist() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input = temp_dir.path().join("input.txt");
        File::create(&input).unwrap();

        let second_input = temp_dir.path().join("input2.txt");

        let out = temp_dir.path().join("out.zip");

        let prompt = MockPrompt::new();
        let prefs = ExtractPrefs::default();

        // Act
        let actual = parse_action(vec![input, second_input, out], &prompt, &prefs);

        // Assert
        assert_that!(matches!(
            actual.unwrap_err(),
            AppError::InputDoesNotExist { path: _ }
        ))
        .is_true();
    }

    #[test]
    fn parse_action_should_prompt_when_last_path_exists() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input = temp_dir.path().join("input.txt");
        File::create(&input).unwrap();

        let second_input = temp_dir.path().join("input.zip");
        File::create(&second_input).unwrap();

        let out = temp_dir.path().join("out.tar");

        let mut prompt = MockPrompt::new();
        prompt
            .expect_path()
            .with(eq("Where do you want to create the archive?"))
            .once()
            .returning({
                let path = out.clone();
                move |_| Ok(path.clone())
            });

        let prefs = ExtractPrefs::default();

        // Act
        let actual = parse_action(vec![input.clone(), second_input.clone()], &prompt, &prefs);

        // Assert
        assert_that!(actual).to_value().is_equal_to(Action::Create {
            inputs: vec![input, second_input],
            archive: out,
        });
    }

    #[test]
    fn parse_action_should_prompt_when_last_path_is_not_an_archive() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input = temp_dir.path().join("input.txt");
        File::create(&input).unwrap();

        let second_input = temp_dir.path().join("input.foo");
        File::create(&second_input).unwrap();

        let out = temp_dir.path().join("out.zip");

        let mut prompt = MockPrompt::new();
        prompt
            .expect_path()
            .with(eq("Where do you want to create the archive?"))
            .once()
            .returning({
                let path = out.clone();
                move |_| Ok(path.clone())
            });

        let prefs = ExtractPrefs::default();

        // Act
        let actual = parse_action(vec![input.clone(), second_input.clone()], &prompt, &prefs);

        // Assert
        assert_that!(actual).to_value().is_equal_to(Action::Create {
            inputs: vec![input, second_input],
            archive: out,
        });
    }

    #[test]
    fn parse_action_should_return_err_when_first_path_does_not_exist() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let missing = temp_dir.path().join("missing.zip");

        // Act
        let actual = parse_action(vec![missing], &MockPrompt::new(), &ExtractPrefs::default());

        // Assert
        assert_that!(actual.unwrap_err().to_string().as_str())
            .is_equal_to("Cannot infer desired functionality from arguments.");
    }

    #[test]
    fn parse_action_should_return_err_when_prompted_archive_name_is_unsupported() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("input.txt");
        File::create(&input).unwrap();
        let out = temp_dir.path().join("out.txt");

        let mut prompt = MockPrompt::new();
        prompt.expect_path().once().returning({
            let path = out.clone();
            move |_| Ok(path.clone())
        });

        // Act
        let actual = parse_action(vec![input], &prompt, &ExtractPrefs::default());

        // Assert
        assert_that!(matches!(
            actual,
            Err(AppError::UnsupportedArchiveName { path }) if path == out
        ))
        .is_true();
    }

    #[test]
    fn parse_action_should_return_err_when_prompted_archive_already_exists() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("input.txt");
        File::create(&input).unwrap();
        let out = temp_dir.path().join("existing.zip");
        File::create(&out).unwrap();

        let mut prompt = MockPrompt::new();
        prompt.expect_path().once().returning({
            let path = out.clone();
            move |_| Ok(path.clone())
        });

        // Act
        let actual = parse_action(vec![input], &prompt, &ExtractPrefs::default());

        // Assert
        assert_that!(matches!(
            actual,
            Err(AppError::ArchiveAlreadyExists { path }) if path == out
        ))
        .is_true();
    }

    #[test]
    fn parse_action_should_return_create_action_when_last_path_is_archive() {
        // Arrange
        let temp_dir = TempDir::new().unwrap();

        let input = temp_dir.path().join("file.txt");
        File::create(&input).unwrap();

        let second_input = temp_dir.path().join("file2.txt");
        File::create(&second_input).unwrap();

        let out = temp_dir.path().join("input.zip");

        let prompt = MockPrompt::new();

        let prefs = ExtractPrefs::default();

        // Act
        let actual = parse_action(
            vec![input.clone(), second_input.clone(), out.clone()],
            &prompt,
            &prefs,
        );

        // Assert
        assert_that!(actual).to_value().is_equal_to(Action::Create {
            inputs: vec![input, second_input],
            archive: out,
        });
    }

    fn prefs_from(args: &[&str]) -> ExtractPrefs {
        Cli::try_parse_from([Cli::SAX].iter().chain(args))
            .unwrap()
            .extract_prefs()
    }

    #[test]
    fn command_should_pass_clap_debug_asserts() {
        Cli::command().debug_assert();
    }

    #[test]
    fn extract_prefs_should_be_defaults_when_no_flags_given() {
        // Act
        let actual = prefs_from(&["a.zip"]);

        // Assert
        assert_that!(actual).is_equal_to(ExtractPrefs {
            strip_top_level_dir: true,
            output_mode: OutputModes::Prompt,
        });
    }

    #[test]
    fn extract_prefs_should_follow_strip_flags() {
        assert_that!(prefs_from(&["--strip", "a.zip"]).strip_top_level_dir).is_true();
        assert_that!(prefs_from(&["--no-strip", "a.zip"]).strip_top_level_dir).is_false();
    }

    #[test]
    fn extract_prefs_should_follow_output_mode_flags() {
        assert_that!(prefs_from(&["--auto", "a.zip"]).output_mode).is_equal_to(OutputModes::Auto);
        assert_that!(prefs_from(&["--prompt", "a.zip"]).output_mode)
            .is_equal_to(OutputModes::Prompt);
        assert_that!(prefs_from(&["--manual", "a.zip"]).output_mode)
            .is_equal_to(OutputModes::Manual);
    }

    #[test]
    fn parse_should_return_err_when_flags_of_one_group_are_combined() {
        for args in [
            ["--strip", "--no-strip"],
            ["--auto", "--prompt"],
            ["--auto", "--manual"],
            ["--prompt", "--manual"],
        ] {
            let actual = Cli::try_parse_from([Cli::SAX, args[0], args[1], "a.zip"]);

            assert_that!(actual.unwrap_err().kind())
                .is_equal_to(clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn help_should_list_the_flags() {
        let help = Cli::command().render_help().to_string();

        for flag in ["--strip", "--no-strip", "--auto", "--prompt", "--manual"] {
            assert_that!(help.as_str()).contains(flag);
        }
    }
}
