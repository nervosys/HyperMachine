//! `POST /machines/{name}/exec/stream`, upgraded to `ih2-exec/1`: one program
//! in a machine, its standard streams carried as raw bytes for as long as it
//! runs.
//!
//! The body says what to run: `{"program", "args", "cwd", "env", "user"}`. No
//! shell is involved. A program that cannot be started is an ordinary error
//! reply; once the connection is upgraded it carries
//! [`ih2_guest_agent::exec_stream`] frames both ways, the last of them how
//! the program ended. Hanging up ends the program and everything it started.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;

use super::{
    api_error, named, running, AppState, Arc, Deserialize, Path, Response, State, StatusCode,
};

/// How long the guest has to start the program.
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// The most a request's body may be: a command line and an environment.
const MAX_REQUEST: usize = 1 << 20;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    user: Option<String>,
}

pub(crate) async fn open(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Err(message) = ih2_api::tcp_tunnel::validate_exec(&request) {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    let (id, vm) = match named(&state, request.headers(), &name) {
        Ok(machine) => match running(&state, request.headers(), &name) {
            Ok((vm, true)) => (machine.id, vm),
            Ok((_, false)) => {
                return api_error(
                    StatusCode::CONFLICT,
                    format!("machine {name} has no guest agent answering"),
                )
            }
            Err(response) => return response,
        },
        Err(response) => return response,
    };
    let (parts, body) = request.into_parts();
    let asked = match axum::body::to_bytes(body, MAX_REQUEST).await {
        Ok(bytes) => serde_json::from_slice::<Asked>(&bytes).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let asked = match asked {
        Ok(asked) => asked,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, format!("what to run: {e}")),
    };
    let opened = vm
        .exec_stream(
            asked.program,
            asked.args,
            asked.cwd,
            asked.env,
            asked.user,
            START_TIMEOUT,
        )
        .await;
    match opened {
        Ok((stream, early)) => {
            match crate::forwards::carry_stream(state, id, stream, early).await {
                Ok(client) => ih2_api::tcp_tunnel::accept_exec(
                    Request::from_parts(parts, Body::empty()),
                    client,
                ),
                Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        Err(e) => api_error(StatusCode::BAD_GATEWAY, e),
    }
}
