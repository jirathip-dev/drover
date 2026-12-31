use anyhow::Result;
use clap::Subcommand;
use drover_core::DroverService;

#[derive(Subcommand)]
pub(crate) enum KeyCmd {
    Create {
        name: String,
        #[arg(
            long,
            help = "The key can list and read, and is refused by every tool that changes something"
        )]
        read_only: bool,
        #[arg(
            long,
            value_name = "KIND",
            value_delimiter = ',',
            help = "The key can list and read, and answer asks of these kinds only, such as `merge-stuck`"
        )]
        answers: Vec<String>,
    },
    Ls,
    Revoke {
        name: String,
    },
}

pub(crate) fn run(cmd: KeyCmd, svc: &DroverService, json: bool) -> Result<()> {
    match cmd {
        KeyCmd::Create {
            name,
            read_only,
            answers,
        } => {
            let key = if answers.is_empty() {
                svc.create_agent_key(&name, read_only)?
            } else {
                svc.create_answer_key(&name, &answers)?
            };
            println!("{key}");
        }
        KeyCmd::Ls => super::emit(json, &svc.list_agent_keys()?, |keys| {
            for k in keys {
                let access = match (k.read_only, k.answers.as_slice()) {
                    (false, _) => "full".into(),
                    (true, []) => "read-only".into(),
                    (true, kinds) => format!("read-only, answers {}", kinds.join(",")),
                };
                println!(
                    "{:<20} created={} revoked={:?} access={access}",
                    k.name, k.created_at, k.revoked_at
                );
            }
        })?,
        KeyCmd::Revoke { name } => println!("revoked={}", svc.revoke_agent_key(&name)?),
    }
    Ok(())
}
