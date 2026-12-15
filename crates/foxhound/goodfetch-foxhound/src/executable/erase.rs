//! The flow `dataset erase` and `run erase` share (ADRs 0016 and 0031): a
//! person answers once at the terminal, after a warning, and only their yes
//! calls the command's operation, on the engine its command line chooses.

use std::process::ExitCode;

use goodfetch_collie::executable::Machine;
use goodfetch_collie::executable::catalog_commands::{Call, OwnCall};
use goodfetch_collie::executable::engine_choice::{self, CommandCall};
use goodfetch_collie::executable::exit_codes;
use goodfetch_collie::executable::output::{self, Human};
use goodfetch_collie::executable::prompts::Prompt;
use goodfetch_engine::{Dependencies, Engine};

/// An erase command's call, its params all read by the catalog's flags.
pub(super) struct Erase {
    /// Where else a person can erase, which the refusal's `fix` names.
    pub(super) elsewhere: Option<&'static str>,
    /// The question the prompt asks: what is erased.
    pub(super) question: fn(&Call) -> String,
    /// What the person is warned of before the question.
    pub(super) warning: &'static str,
    /// What the command prints when the person answers no.
    pub(super) declined: &'static str,
}

impl OwnCall for Erase {
    fn run(
        self: Box<Self>,
        call: &Call,
        engine: &Engine,
        dependencies: Dependencies,
        machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        let prompt = Prompt {
            operation: call.operation(),
            elsewhere: self.elsewhere,
        };
        let asked = prompt
            .person_present(call.json(), human)
            .and_then(|()| prompt.ask(&(self.question)(call), Some(self.warning), human));
        match asked {
            Ok(true) => {}
            Ok(false) => {
                output::line(self.declined);
                return ExitCode::from(exit_codes::SUCCESS);
            }
            Err(exit) => return exit,
        }
        let command_call = CommandCall::of(call.operation(), call.params_value());
        let warn = |text: &str| human.warning(text);
        let reach = call.reach(machine, &warn);
        let answer =
            engine_choice::call(engine, dependencies, call.product(), &reach, command_call);
        match answer.into_result() {
            Ok(result) => {
                call.print(&result, human);
                ExitCode::from(exit_codes::SUCCESS)
            }
            Err(failure) => call.failed(failure, human),
        }
    }
}
