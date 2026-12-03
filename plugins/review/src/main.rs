// SPDX-License-Identifier: Apache-2.0

//! Plugin for querying what percentage of pull requests were merged without review

use anyhow::Context as _;
use clap::Parser;
use hipcheck_sdk::{LogLevel, prelude::*, types::Target};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{result::Result as StdResult, sync::OnceLock};

#[derive(Deserialize)]
struct Config {
	#[serde(rename = "percent-threshold")]
	percent_threshold: Option<f64>,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PullRequest {
	pub id: u64,
	pub reviews: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PullReview {
	pub pull_request: PullRequest,
	pub has_review: bool,
}

/// Returns whether each commit in a repo was merged with a review
#[query]
async fn review(engine: &mut PluginEngine, value: Target) -> Result<Vec<bool>> {
	tracing::info!("running review query");

	// Confirm that the target is a GitHub repo
	let Some(remote) = value.remote else {
		tracing::error!("target repository does not have a remote repository URL");
		return Err(Error::UnexpectedPluginQueryInputFormat);
	};

	if !matches!(&remote.known_remote, Some(KnownRemote::GitHub { .. })) {
		tracing::error!(
			"target repository is not a GitHub repository or else is missing GitHub repo information"
		);
		return Err(Error::UnexpectedPluginQueryInputFormat);
	}

	// Get a list of all pull requests to the repo, with their corresponding number of reviews
	let value = engine
		.query("mitre/github/pr_reviews", remote)
		.await
		.context("failed to get pull request reviews from GitHub")?;

	let pull_requests: Vec<PullRequest> = serde_json::from_value(value)
		.map_err(|source| Error::InvalidJsonInQueryOutput(Box::new(source)))?;

	tracing::trace!("got pull requests [requests='{:#?}']", pull_requests);

	// Create a Vec big enough to hold every single pull request
	let mut pull_reviews = Vec::with_capacity(pull_requests.len());

	pull_reviews.extend(pull_requests.into_iter().map(|pr| pr.reviews > 0));

	tracing::info!("completed review query");
	Ok(pull_reviews)
}

#[derive(Clone, Debug)]
struct ReviewPlugin;

impl Plugin for ReviewPlugin {
	const PUBLISHER: &'static str = "mitre";

	const NAME: &'static str = "review";

	fn set_config(&self, config: Value) -> StdResult<(), ConfigError> {
		let conf =
			serde_json::from_value::<Config>(config).map_err(|e| ConfigError::Unspecified {
				message: e.to_string().into_boxed_str(),
			})?;
		CONFIG.set(conf).map_err(|_e| ConfigError::InternalError {
			message: "config was already set".to_owned().into_boxed_str(),
		})
	}

	fn default_policy_expr(&self) -> Result<String> {
		let Some(conf) = CONFIG.get() else {
			tracing::error!("tried to access config before set by Hipcheck core!");
			return Err(Error::UnspecifiedQueryState);
		};

		let threshold = conf.percent_threshold.unwrap_or(0.05);

		Ok(format!(
			"(lte (divz (count (filter (eq #f) $)) (count $)) {})",
			threshold
		))
	}

	fn explain_default_query(&self) -> Result<Option<String>> {
		Ok(Some(
			"commits to the repo indicating review or not".to_string(),
		))
	}

	queries! {
		#[default] review,
	}
}

#[derive(Parser, Debug)]
struct Args {
	#[arg(long)]
	port: u16,

	#[arg(long, default_value_t=LogLevel::Error)]
	log_level: LogLevel,

	#[arg(trailing_var_arg(true), allow_hyphen_values(true), hide = true)]
	unknown_args: Vec<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
	let args = Args::try_parse().unwrap();
	PluginServer::register(ReviewPlugin {}, args.log_level)
		.listen_local(args.port)
		.await
}

#[cfg(test)]
mod test {
	use super::*;

	use hipcheck_sdk::types::{KnownRemote, LocalGitRepo, RemoteGitRepo};
	use std::result::Result as StdResult;
	use url::Url;

	fn remote() -> RemoteGitRepo {
		RemoteGitRepo {
			url: Url::parse("https://github.com/expressjs/express.git").unwrap(),
			known_remote: Some(KnownRemote::GitHub {
				owner: "expressjs".to_string(),
				repo: "express".to_string(),
			}),
		}
	}

	fn mock_responses() -> StdResult<MockResponses, Error> {
		let pr1 = PullRequest { id: 1, reviews: 1 };
		let pr2 = PullRequest { id: 2, reviews: 3 };
		let pr3 = PullRequest { id: 3, reviews: 0 };
		let pr4 = PullRequest { id: 4, reviews: 1 };
		let prs = vec![pr1, pr2, pr3, pr4];

		// Mock the pull request reviews returned for the remote repository.
		let mut mock_responses = MockResponses::new();
		mock_responses.insert("mitre/github/pr_reviews", remote(), Ok(prs))?;
		Ok(mock_responses)
	}

	#[tokio::test]
	async fn test_review() {
		let target = Target {
			specifier: "express".to_string(),
			local: LocalGitRepo {
				path: "/home/users/me/.cache/hipcheck/clones/github/expressjs/express/".to_string(),
				git_ref: "main".to_string(),
			},
			remote: Some(remote()),
			package: None,
		};

		let mut engine = PluginEngine::mock(mock_responses().unwrap());
		let result = review(&mut engine, target).await.unwrap();

		let expected = vec![true, true, false, true];

		assert_eq!(result, expected);
	}

	#[tokio::test]
	async fn test_review_missing_remote() {
		let target = Target {
			specifier: "express".to_string(),
			local: LocalGitRepo {
				path: "/home/users/me/.cache/hipcheck/clones/github/expressjs/express/".to_string(),
				git_ref: "main".to_string(),
			},
			remote: None,
			package: None,
		};

		let mut engine = PluginEngine::mock(MockResponses::new());
		let result = review(&mut engine, target).await;

		assert!(matches!(
			result,
			Err(Error::UnexpectedPluginQueryInputFormat)
		));
	}

	#[tokio::test]
	async fn test_review_missing_known_remote() {
		let target = Target {
			specifier: "express".to_string(),
			local: LocalGitRepo {
				path: "/home/users/me/.cache/hipcheck/clones/github/expressjs/express/".to_string(),
				git_ref: "main".to_string(),
			},
			remote: Some(RemoteGitRepo {
				url: Url::parse("https://example.com/express.git").unwrap(),
				known_remote: None,
			}),
			package: None,
		};

		let mut engine = PluginEngine::mock(MockResponses::new());
		let result = review(&mut engine, target).await;

		assert!(matches!(
			result,
			Err(Error::UnexpectedPluginQueryInputFormat)
		));
	}

	#[tokio::test]
	async fn test_review_query_failure() {
		let target = Target {
			specifier: "express".to_string(),
			local: LocalGitRepo {
				path: "/home/users/me/.cache/hipcheck/clones/github/expressjs/express/".to_string(),
				git_ref: "main".to_string(),
			},
			remote: Some(remote()),
			package: None,
		};

		let mut mock_responses = MockResponses::new();
		mock_responses
			.insert(
				"mitre/github/pr_reviews",
				remote(),
				Err::<Vec<PullRequest>, _>(Error::SessionChannelClosed),
			)
			.unwrap();

		let mut engine = PluginEngine::mock(mock_responses);
		let result = review(&mut engine, target).await;

		let error = result.expect_err("review should propagate query failure");

		assert_eq!(
			error.to_string(),
			"failed to get pull request reviews from GitHub"
		);

		// The mock engine converts injected errors into
		// UnexpectedPluginQueryInputFormat.
		assert!(matches!(
			std::error::Error::source(&error).and_then(|source| source.downcast_ref::<Error>()),
			Some(Error::UnexpectedPluginQueryInputFormat)
		));
	}
}
