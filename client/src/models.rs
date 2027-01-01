use super::*;
use clap::Args;
use ting_skills::models::{Options, render};

#[derive(Args)]
pub struct HostOptions {
    /// Select a ting by slug or ID
    #[arg(long = "in", global = true)]
    ting: Option<String>,
    /// Fetch model metadata for --provider before listing
    #[arg(long, requires = "provider", conflicts_with = "cursor")]
    refresh: bool,
}

pub fn run(c: &Client, options: Options<HostOptions>, json: bool) -> Result<()> {
    let params = options.params().map_err(anyhow::Error::msg)?;
    let ting = resources::select(c, options.host.ting.as_deref())?;
    let path = format!("tings/{ting}/models");
    if options.host.refresh {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("provider", &params["provider"])
            .finish();
        c.call("POST", &format!("{path}/refresh?{query}"), json!({}))?;
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&params)
        .finish();
    let v = c.call_read("GET", &format!("{path}?{query}"), Value::Null)?;
    if json {
        println!("{v}");
    } else {
        let (stdout, stderr) = render(options.action.as_ref(), &v).map_err(anyhow::Error::msg)?;
        print!("{stdout}");
        eprint!("{stderr}");
    }
    Ok(())
}
