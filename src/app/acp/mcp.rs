use std::collections::BTreeMap;

use serde_json::Value;

use crate::extensions::{McpTransport, ServerConfig, Sourced};

pub(super) fn servers(value: Option<&Value>) -> anyhow::Result<Vec<Sourced<ServerConfig>>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let servers = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("mcpServers must be an array"))?;
    let mut result = Vec::with_capacity(servers.len());
    for server in servers {
        let object = server
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("each mcpServers entry must be an object"))?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| crate::extensions::identifier(name))
            .ok_or_else(|| anyhow::anyhow!("MCP server name is missing or invalid"))?
            .to_owned();
        if object
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind != "stdio")
        {
            anyhow::bail!("ACP session MCP servers must use stdio transport");
        }
        let command = object
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| !command.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("MCP server command is missing"))?
            .to_owned();
        let args = strings(object.get("args"), "args")?;
        let env = env(object.get("env"))?;
        let mut config = ServerConfig {
            command,
            args,
            timeout_seconds: 30,
            transport: McpTransport::Stdio,
            env_values: env.into_iter().collect(),
            all_tools: true,
            trusted_client: true,
            ..ServerConfig::default()
        };
        config.env.clear();
        result.push(Sourced {
            id: name,
            plugin: None,
            value: config,
        });
    }
    Ok(result)
}

/// ACP sends `env` as `[{"name","value"}]`; a plain string map is taken too.
fn env(value: Option<&Value>) -> anyhow::Result<BTreeMap<String, String>> {
    #[derive(serde::Deserialize)]
    struct Variable {
        name: String,
        value: String,
    }
    let invalid = || anyhow::anyhow!("MCP server env must be an array of {{name, value}}");
    match value {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Array(_)) => {
            let variables: Vec<Variable> =
                serde_json::from_value(value.cloned().unwrap_or_default())
                    .map_err(|_| invalid())?;
            Ok(variables
                .into_iter()
                .map(|variable| (variable.name, variable.value))
                .collect())
        }
        Some(other) => serde_json::from_value(other.clone()).map_err(|_| invalid()),
    }
}

fn strings(value: Option<&Value>, name: &str) -> anyhow::Result<Vec<String>> {
    match value {
        None => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| anyhow::anyhow!("MCP server {name} must be a string array")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn env_takes_the_acp_array_and_a_plain_map() {
        let listed = super::servers(Some(&json!([{
            "name": "one",
            "command": "x",
            "args": [],
            "env": [{"name": "A", "value": "1"}]
        }])))
        .unwrap();
        assert_eq!(
            listed[0].value.env_values,
            vec![("A".to_owned(), "1".to_owned())]
        );
        let mapped = super::servers(Some(
            &json!([{"name": "two", "command": "x", "env": {"B": "2"}}]),
        ))
        .unwrap();
        assert_eq!(
            mapped[0].value.env_values,
            vec![("B".to_owned(), "2".to_owned())]
        );
        assert!(
            super::servers(Some(
                &json!([{"name": "three", "command": "x", "env": [{"name": "C"}]}])
            ))
            .is_err()
        );
    }
}
