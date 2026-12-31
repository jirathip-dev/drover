use super::{emit, in_managed_lane};
use anyhow::{ensure, Context, Result};
use drover_core::DroverService;

#[derive(clap::Args)]
pub struct Args {
    #[arg(help = "The number of the text, as the notice or the ask gives it")]
    id: Option<i64>,
}

pub fn run(svc: &DroverService, args: &Args, json: bool) -> Result<()> {
    ensure!(
        !in_managed_lane(),
        "`drover held` is for the owner: run it outside a lane"
    );
    let texts = svc.with_store_ro(drover_core::db::Store::held_texts)??;
    let Some(id) = args.id else {
        return emit(json, &texts, |texts| {
            for t in texts {
                let issue = t.issue.map_or_else(String::new, |n| format!("#{n}"));
                println!("{} {}{issue} {}", t.id, t.repo, t.what);
            }
        });
    };
    let found = texts.into_iter().find(|t| t.id == id);
    let text = found.with_context(|| format!("no held text {id}; `drover held` lists them all"))?;
    emit(json, &text, |t| println!("{}", t.text))
}
