//! Force stop, from the end of a thread and from the sidebar's notice about a strained machine
//! (`useForceStopThread.ts`).

use gpui_kit::{App, Entity, Global};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ServerKey;

use crate::i18n::t;
use crate::session::Session;
use crate::toast::{self, Toast};

/// The threads being force stopped, wherever that was asked for.
#[derive(Default)]
struct Stopping(Vec<ThreadId>);

impl Global for Stopping {}

/// `useForceStopThread`: ends an agent that no longer answers Stop.
pub fn force_stop(
    session: &Entity<Session>,
    server: ServerKey,
    thread: ThreadId,
    run: Option<&str>,
    cx: &mut App,
) {
    let stopping = cx.default_global::<Stopping>();
    if stopping.0.contains(&thread) {
        return;
    }
    stopping.0.push(thread.clone());
    let mut fields = json!({ "threadId": thread });
    if let Some(run) = run {
        fields["runId"] = run.into();
    }
    let answer = session
        .read(cx)
        .send_request(server, "orchestration.forceStopThread", fields);
    let session = session.clone();
    cx.spawn(async move |cx| {
        let answer = answer.await;
        cx.update(|cx| {
            cx.default_global::<Stopping>().0.retain(|id| *id != thread);
            session.update(cx, |_, cx| cx.notify());
            match answer {
                Err(error) => toast::show(
                    Toast::new(toast::Kind::Error, t("Could not force stop the agent"))
                        .description(error),
                    cx,
                ),
                Ok(result) => settled(&result, cx),
            }
        });
    })
    .detach();
}

fn settled(result: &Value, cx: &mut App) {
    let info = |title: &'static str| Toast::new(toast::Kind::Info, title);
    match result["outcome"].as_str() {
        Some("releasing") => {
            toast::show(
                info(t("Turn stopped; the agent is still shutting down")),
                cx,
            );
        }
        Some("shared") => {
            let others = result["sharedWithThreadIds"].as_array().map_or(0, Vec::len);
            let description = match others {
                0 => "It is shared with other working threads. Stop those to free it.".into(),
                _ => tr!(
                    "It is shared with {others} working threads. Stop those to free it.",
                    others
                ),
            };
            toast::show(
                info(t("Turn stopped; the agent process kept running")).description(description),
                cx,
            );
        }
        _ => {}
    }
}

pub fn is_stopping(thread: &ThreadId, cx: &App) -> bool {
    cx.try_global::<Stopping>()
        .is_some_and(|stopping| stopping.0.contains(thread))
}
