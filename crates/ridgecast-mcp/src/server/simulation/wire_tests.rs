use crate::server::{RidgeCastServer, ServerOptions};
use ridgecast_engine::headless::{EngineOptions, NetworkAccess};
use rmcp::{ServiceExt, model::ProtocolVersion};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

/// Exercise the same newline-delimited byte transport as stdio without starting
/// a second process or enabling the MCP client feature.
struct Connection {
    read: BufReader<ReadHalf<DuplexStream>>,
    write: WriteHalf<DuplexStream>,
    next_id: u64,
}

impl Connection {
    async fn send(&mut self, message: Value) {
        let mut bytes = serde_json::to_vec(&message).unwrap();
        bytes.push(b'\n');
        self.write.write_all(&bytes).await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let mut line = String::new();
        assert_ne!(self.read.read_line(&mut line).await.unwrap(), 0, "{method}");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id, "{method}");
        response
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
            .await
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.call(name, arguments).await;
        let content = &response["result"]["structuredContent"];
        assert!(content.is_object(), "{name} returned {response}");
        content.clone()
    }

    async fn finish(&mut self, arguments: Value) -> Value {
        let started = self.tool("simulate_traffic", arguments).await;
        let id = started["job_id"].as_str().unwrap();
        loop {
            let status = self
                .tool("get_simulation_result", json!({"job_id":id}))
                .await;
            match status["state"].as_str() {
                Some("succeeded") => return status,
                Some("running") => tokio::time::sleep(Duration::from_millis(5)).await,
                _ => panic!("Unexpected simulation job status {status}"),
            }
        }
    }
}

fn with_server(test: impl AsyncFnOnce(&mut Connection)) {
    let root = tempfile::tempdir().unwrap();
    let server = RidgeCastServer::new(ServerOptions {
        allowed_dirs: vec![root.path().into()],
        engine: EngineOptions {
            cache_dir: Some(root.path().join("cache")),
            workspace: Some(root.path().into()),
            access: NetworkAccess::Offline,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), async {
            let (client, server_io) = tokio::io::duplex(64 * 1024);
            let service = tokio::spawn(async move {
                server
                    .serve(server_io)
                    .await
                    .unwrap()
                    .waiting()
                    .await
                    .unwrap();
            });
            let (read, write) = tokio::io::split(client);
            let mut client = Connection {
                read: BufReader::new(read),
                write,
                next_id: 1,
            };
            let version = ProtocolVersion::LATEST_WITH_INITIALIZE;
            let init = client
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": version,
                        "capabilities": {},
                        "clientInfo": {"name":"traffic wire test","version":"1"}
                    }),
                )
                .await;
            assert_eq!(init["result"]["protocolVersion"], json!(version), "{init}");
            client
                .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .await;
            test(&mut client).await;
            drop(client);
            service.await.unwrap();
        })
        .await
        .expect("MCP traffic test timed out");
    });
}

#[test]
fn simulation_wire_lists_tools_validates_arguments_and_compares_relays() {
    with_server(async |client| {
        let list = client.request("tools/list", json!({})).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        for (name, field) in [
            ("simulate_traffic", "scenarios"),
            ("get_simulation_result", "job_id"),
        ] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            assert!(tool["inputSchema"]["properties"].get(field).is_some());
        }

        let mixed_source = client
            .call(
                "simulate_traffic",
                json!({
                    "scenarios":[{"scenario_id":"relay-v1","path":"study.json","sha256":""}],
                    "seeds":[1]
                }),
            )
            .await;
        assert_eq!(mixed_source["result"]["isError"], true, "{mixed_source}");
        let unknown_fixture = client
            .call(
                "simulate_traffic",
                json!({
                    "scenarios":[{"scenario_id":"missing"}], "seeds":[1]
                }),
            )
            .await;
        assert_eq!(
            unknown_fixture["error"]["message"],
            "Unknown simulation scenario ID"
        );

        let report = client
            .finish(json!({
                "scenarios":[{"scenario_id":"relay-v1"},{"scenario_id":"relay-off-v1"}],
                "seeds":[33,11,22], "detail_cap":200
            }))
            .await;
        let result = &report["result"];
        assert_eq!(result["complete"], true);
        assert_eq!(result["summary"]["paired_delta"], -1.);
        assert_eq!(result["summary"]["interval_95"], json!([-1., -1.]));
        let trials = result["summary"]["trials"].as_array().unwrap();
        assert_eq!(trials.len(), 3);
        for (trial, seed) in trials.iter().zip([33, 11, 22]) {
            assert_eq!(trial["seed"], seed);
            assert_eq!(trial["runs"][0]["summary"]["timely"], 1);
            assert_eq!(trial["runs"][1]["summary"]["timely"], 0);
            assert!(trial["runs"][0].get("trace").is_none());
        }

        let page = client
            .tool(
                "get_simulation_result",
                json!({
                    "job_id":report["job_id"], "trace":{"trial":2,"variant":1,"offset":0,"limit":1}
                }),
            )
            .await;
        assert_eq!(page["trace"]["rows"].as_array().unwrap().len(), 1);
        assert_eq!(page["trace"]["rows"][0]["actor"], 1);
        assert_eq!(page["trace"]["rows"][0]["message"], 1);
        assert_eq!(page["trace"]["next_offset"], 1);
    });
}

#[test]
fn simulation_wire_expired_trace_cannot_read_a_different_jobs_rows() {
    with_server(async |client| {
        let arguments = |seed, detail_cap| {
            json!({
                "scenarios":[{"scenario_id":"relay-v1"}], "seeds":[seed], "detail_cap":detail_cap
            })
        };
        let page = |job_id: &Value, offset| {
            json!({
                "job_id":job_id, "trace":{"trial":0,"variant":0,"offset":offset,"limit":100}
            })
        };
        let first = client.finish(arguments(10, 4)).await;
        let mut newest = Value::Null;
        for seed in 11..=17 {
            newest = client.finish(arguments(seed, 4)).await;
        }
        let oldest = &first["job_id"];
        let retained = client.tool("get_simulation_result", page(oldest, 0)).await;
        assert_eq!(retained["trace"]["rows"].as_array().unwrap().len(), 4);
        assert_eq!(retained["trace"]["truncated"], true);
        assert!(retained["trace"]["next_offset"].is_null());

        let no_trace = client.finish(arguments(24, 0)).await;
        let missing = client
            .call("get_simulation_result", page(&no_trace["job_id"], 0))
            .await;
        assert_eq!(
            missing["error"]["message"],
            "No trace retained for this job"
        );
        let retained = client.tool("get_simulation_result", page(oldest, 0)).await;
        assert_eq!(retained["trace"]["rows"].as_array().unwrap().len(), 4);

        let ninth = client.finish(arguments(25, 7)).await;
        let expired = client.call("get_simulation_result", page(oldest, 0)).await;
        assert_eq!(expired["error"]["message"], "Trace artifact expired");
        let summary = client
            .tool("get_simulation_result", json!({"job_id":oldest}))
            .await;
        assert_eq!(summary["result"], first["result"]);
        let page_newest = client
            .tool("get_simulation_result", page(&newest["job_id"], 0))
            .await;
        assert_eq!(page_newest["trace"]["rows"].as_array().unwrap().len(), 4);
        let page_ninth = client
            .tool("get_simulation_result", page(&ninth["job_id"], 0))
            .await;
        assert_eq!(page_ninth["trace"]["rows"].as_array().unwrap().len(), 7);
        let out_of_range = client
            .call("get_simulation_result", page(&ninth["job_id"], 8))
            .await;
        assert_eq!(out_of_range["error"]["message"], "Invalid trace offset");
    });
}
