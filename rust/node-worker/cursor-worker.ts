// The Cursor SDK worker on its own: T3's `__cursor-sdk-worker` without the rest of the server.
import * as NodeServices from "@effect/platform-node/NodeServices";
import { runCursorSdkWorker } from "@t3tools/provider-cursor/server/worker";

await runCursorSdkWorker(NodeServices.layer);
