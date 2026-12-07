// SPDX-License-Identifier: Apache-2.0

pub use crate::plugin::{HcPluginCore, PluginExecutor, PluginWithConfig};
use crate::{
	Result,
	cache::plugin::HcPluginCache,
	error::Context,
	hc_error,
	plugin::{
		Plugin, PluginManifest, PluginResponse, QueryResult, get_current_arch, get_plugin_key,
		retrieve_plugins,
	},
	policy::PolicyFile,
	policy_exprs::Expr,
};
use futures::future::{BoxFuture, FutureExt};
use serde_json::Value;
use std::sync::{Arc, LazyLock};
use tokio::runtime::{Handle, Runtime};

mod salsa_cache;

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().unwrap());

/// Format a plugin query identifier for diagnostic messages.
fn query_identifier(publisher: &str, plugin: &str, query: &str) -> String {
	let plugin_key = get_plugin_key(publisher, plugin);

	if query.is_empty() {
		plugin_key
	} else {
		format!("{plugin_key}/{query}")
	}
}

/// Provides access to all of the running plugins
pub trait PluginCore {
	fn core(&self) -> Arc<HcPluginCore>;
}

#[salsa::db]
pub trait HcEngine: salsa::Database + PluginCore {
	/// Retrieve the default policy expression for a plugin, if there is one
	fn default_policy_expr(&self, publisher: String, plugin: String) -> Result<Option<Expr>> {
		let core = self.core();
		let key = get_plugin_key(publisher.as_str(), plugin.as_str());
		let Some(p_handle) = core.plugins.get(&key) else {
			return Err(hc_error!("No such plugin {}", key));
		};
		Ok(p_handle.get_default_policy_expr().cloned())
	}

	/// Retrieve the default query explanation for a plugin, if there is one
	fn default_query_explanation(
		&self,
		publisher: String,
		plugin: String,
	) -> Result<Option<String>> {
		let core = self.core();
		let key = get_plugin_key(publisher.as_str(), plugin.as_str());
		let Some(p_handle) = core.plugins.get(&key) else {
			return Err(hc_error!("Plugin '{}' not found", key,));
		};
		Ok(p_handle.get_default_query_explanation().cloned())
	}

	/// query a plugin and return the result
	fn query(
		&self,
		publisher: String,
		plugin: String,
		query: String,
		key: Value,
	) -> Result<QueryResult>;
}

/// `HcEngineImpl` and `Session` are able to share this default implementation and are
/// able to take advantage of salsa caching when making a query
#[salsa::db]
impl<T: Sized + salsa::Database + PluginCore> HcEngine for T {
	fn query(
		&self,
		publisher: String,
		plugin: String,
		query: String,
		key: Value,
	) -> Result<QueryResult> {
		let publisher = salsa_cache::SalsaPublisher::new(self, publisher);
		let plugin = salsa_cache::SalsaPlugin::new(self, plugin);
		let query = salsa_cache::SalsaQuery::new(self, query);
		let key = salsa_cache::SalsaKey::new(self, key);
		salsa_cache::query_with_salsa(self, publisher, plugin, query, key)
	}
}

// Demonstration of how the above `query()` function would be implemented as async
pub fn async_query(
	core: Arc<HcPluginCore>,
	publisher: String,
	plugin: String,
	query: String,
	key: Value,
) -> BoxFuture<'static, Result<QueryResult>> {
	async move {
		let hash_key = get_plugin_key(publisher.as_str(), plugin.as_str());
		let identifier = query_identifier(&publisher, &plugin, &query);

		// Find the plugin
		let Some(p_handle) = core.plugins.get(&hash_key) else {
			return Err(hc_error!("No such plugin {}", hash_key).context(identifier.clone()));
		};
		// Initiate the query. If remote closed or we got our response immediately,
		// return
		log::trace!("Querying: {query}, key: {key:?}");
		let mut ar = match p_handle
			.query(query, key)
			.await
			.with_context(|| identifier.clone())?
		{
			PluginResponse::RemoteClosed => {
				return Err(
					hc_error!("Plugin channel closed unexpected").context(identifier.clone())
				);
			}
			PluginResponse::Completed(v) => {
				return Ok(v);
			}
			PluginResponse::AwaitingResult(a) => a,
		};
		// Otherwise, the plugin needs more data to continue. Recursively query
		// (with salsa memo-ization) to get the needed data, and resume our
		// current query by providing the plugin the answer.
		loop {
			log::trace!("Awaiting result, now recursing");
			let mut answers = vec![];
			// per RFD 0009, each key will be used to query `salsa` independently
			for key in ar.key.clone() {
				// since one key is used to query `salsa`, there will only be one value returned and
				// the `pop().unwrap() is safe`
				let value = async_query(
					Arc::clone(&core),
					ar.publisher.clone(),
					ar.plugin.clone(),
					ar.query.clone(),
					key,
				)
				.await?
				.value
				.pop()
				.unwrap();
				answers.push(value);
			}
			log::trace!("Resuming query with answers {:#?}", answers);
			ar = match p_handle
				.resume_query(ar, answers)
				.await
				.with_context(|| identifier.clone())?
			{
				PluginResponse::RemoteClosed => {
					return Err(
						hc_error!("Plugin channel closed unexpected").context(identifier.clone())
					);
				}
				PluginResponse::Completed(v) => {
					return Ok(v);
				}
				PluginResponse::AwaitingResult(a) => a,
			};
		}
	}
	.boxed()
}

#[salsa::db]
#[derive(Clone)]
pub struct HcEngineImpl {
	// Query storage
	storage: salsa::Storage<Self>,
	// handle to the plugins
	core: Arc<HcPluginCore>,
}

#[salsa::db]
impl salsa::Database for HcEngineImpl {}

impl PluginCore for HcEngineImpl {
	fn core(&self) -> Arc<HcPluginCore> {
		self.core.clone()
	}
}

impl HcEngineImpl {
	// Really HcEngineImpl and HcPluginCore do the same thing right now, except HcPluginCore
	// has an async constructor. If we can manipulate salsa to accept async functions, we
	// could consider merging the two structs. Although maybe its wise to keep HcPluginCore
	// independent of Salsa.
	pub fn new(executor: PluginExecutor, plugins: Vec<PluginWithConfig>) -> Result<Self> {
		let runtime = RUNTIME.handle();
		log::info!("Starting HcPluginCore");
		let core = runtime.block_on(HcPluginCore::new(executor, plugins))?;
		let engine = HcEngineImpl {
			storage: Default::default(),
			core: Arc::new(core),
		};
		Ok(engine)
	}
	pub fn runtime() -> &'static Handle {
		RUNTIME.handle()
	}
	// TODO - "run" function that takes analysis heirarchy and target, and queries each
	// analysis plugin to kick off the execution
}

pub async fn start_plugins(
	policy_file: &PolicyFile,
	plugin_cache: &HcPluginCache,
	executor: PluginExecutor,
) -> Result<Arc<HcPluginCore>> {
	let current_arch = get_current_arch();

	// retrieve, verify and extract all required plugins
	let required_plugin_names = retrieve_plugins(&policy_file.plugins.0, plugin_cache)?;

	let mut plugins = vec![];
	for plugin_id in required_plugin_names.iter() {
		let plugin_kdl = plugin_cache.plugin_kdl(plugin_id);
		let working_dir = plugin_kdl
			.parent()
			.expect("The plugin.kdl is always in the plugin cache")
			.to_owned();
		let plugin_manifest = PluginManifest::from_file(plugin_kdl)?;
		let entrypoint = plugin_manifest
			.get_entrypoint(&current_arch)
			.ok_or_else(|| {
				hc_error!(
					"Could not find {} entrypoint for {}",
					current_arch,
					plugin_id
				)
			})?;

		let plugin = Plugin {
			name: plugin_id.to_policy_file_plugin_identifier(),
			version: plugin_id.version().clone(),
			working_dir,
			entrypoint,
		};

		// find and serialize config for plugin
		let config = policy_file
			.get_config(plugin_id.to_policy_file_plugin_identifier().as_str())
			.ok_or_else(|| hc_error!("Could not find config for {}", plugin_id))?;
		let config = serde_json::to_value(&config).map_err(|_e| {
			hc_error!(
				"Error serializing config for {}",
				plugin_id.to_policy_file_plugin_identifier()
			)
		})?;

		let plugin_with_config = PluginWithConfig(plugin, config);
		plugins.push(plugin_with_config);
	}

	let core = HcPluginCore::new(executor, plugins).await?;
	Ok(Arc::new(core))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::collections::HashMap;

	#[test]
	fn query_identifier_with_named_query() {
		assert_eq!(
			query_identifier("mitre", "github", "repo_collaborators"),
			"mitre/github/repo_collaborators"
		);
	}

	#[test]
	fn query_identifier_with_default_query() {
		assert_eq!(
			query_identifier("mitre", "affiliation", ""),
			"mitre/affiliation"
		);
	}
	#[test]
	fn salsa_query_preserves_missing_plugin_context() {
		let engine = HcEngineImpl {
			storage: Default::default(),
			core: Arc::new(HcPluginCore {
				plugins: HashMap::new(),
			}),
		};

		let error = engine
			.query(
				"mitre".to_owned(),
				"github".to_owned(),
				"repo_collaborators".to_owned(),
				serde_json::json!(null),
			)
			.err()
			.expect("query should fail when plugin is missing");

		let messages: Vec<String> = error.chain().map(|cause| cause.to_string()).collect();

		assert_eq!(
			messages,
			vec![
				"mitre/github/repo_collaborators",
				"No such plugin mitre/github",
			]
		);
	}

	#[tokio::test]
	async fn async_query_preserves_missing_plugin_context() {
		let core = Arc::new(HcPluginCore {
			plugins: HashMap::new(),
		});

		let error = async_query(
			core,
			"mitre".to_owned(),
			"github".to_owned(),
			"repo_collaborators".to_owned(),
			serde_json::json!(null),
		)
		.await
		.err()
		.expect("query should fail when plugin is missing");

		let messages: Vec<String> = error.chain().map(|cause| cause.to_string()).collect();

		assert_eq!(
			messages,
			vec![
				"mitre/github/repo_collaborators",
				"No such plugin mitre/github",
			]
		);
	}
}
