// T3 Code's workflow engine as a worker of the Rust server. Everything under
// `apps/server/src/workflows` runs here unchanged, on the server's own statev2.sqlite; what it asks
// of the rest of the server (threads, projects, issues, pull requests, settings) goes to the Rust
// server as `host` frames. NDJSON on stdio:
//   in:  init, settings, call, subscribe, cancel, hostResult, close
//   out: ready, exit, chunk, host, hostCancel
import { Console } from "node:console";
import * as NodeReadline from "node:readline";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import {
  OrchestrationV2ConversationMessage,
  OrchestrationV2ProviderTurn,
  OrchestrationV2Run,
  OrchestrationV2ThreadShell,
  OrchestrationV2TurnItem,
  OrchestratorMcpFailure,
  Project,
  ServerProvider,
  ServerSettings,
  WorkflowRequestError,
  WsRpcGroup,
} from "@t3tools/contracts";
import * as NodeSqliteClient from "@t3tools/shared/nodeSqliteClient";
import * as Cause from "effect/Cause";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Fiber from "effect/Fiber";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as PubSub from "effect/PubSub";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import * as Rpc from "effect/rpc/Rpc";
import * as RpcSchema from "effect/rpc/RpcSchema";
import * as SqlClient from "effect/sql/SqlClient";

import * as ServerConfig from "#t3-server/config.ts";
import * as ServerEnvironment from "#t3-server/environment/ServerEnvironment.ts";
import * as IssueService from "#t3-server/issue/IssueService.ts";
import * as MilestoneHub from "#t3-server/milestones/MilestoneHub.ts";
import * as ThreadIssueService from "#t3-server/orchestration-v2/ThreadIssueService.ts";
import * as ThreadLaunch from "#t3-server/orchestration-v2/ThreadLaunchService.ts";
import * as ThreadManagement from "#t3-server/orchestration-v2/ThreadManagementService.ts";
import * as PeerLinks from "#t3-server/peer/PeerLinks.ts";
import * as PeerMcpClient from "#t3-server/peer/PeerMcpClient.ts";
import * as ProjectService from "#t3-server/project/ProjectService.ts";
import * as ProviderRegistry from "#t3-server/provider/ProviderRegistry.ts";
import * as PullRequestService from "#t3-server/pullRequest/PullRequestService.ts";
import * as ServerSettingsModule from "#t3-server/serverSettings.ts";
import * as WorkflowForge from "#t3-server/workflows/WorkflowForge.ts";
import * as WorkflowRuntime from "#t3-server/workflows/WorkflowRuntime.ts";
import * as Workflows from "#t3-server/workflows/Workflows.ts";

type Json = Record<string, any>;

// Stdout carries frames, and a definition may print: what it prints goes to stderr, as the
// server's log.
const write = process.stdout.write.bind(process.stdout);
process.stdout.write = process.stderr.write.bind(process.stderr) as typeof process.stdout.write;
globalThis.console = new Console(process.stderr, process.stderr);
const send = (frame: Json) => {
  write(`${JSON.stringify(frame)}\n`);
};

// Host calls -----------------------------------------------------------------------------------

let hostIds = 0;
const waiting = new Map<number, (result: Json) => void>();
/** Asks the Rust server for something. An error it answers with fails as an `Error`. */
const host = (method: string, args: unknown): Effect.Effect<any, Json> =>
  Effect.callback<any, Json>((resume) => {
    const id = ++hostIds;
    waiting.set(id, (result) =>
      resume(result.ok === true ? Effect.succeed(result.value) : Effect.fail(result.error)),
    );
    send({ type: "host", id, method, args });
    return Effect.sync(() => {
      if (waiting.delete(id)) send({ type: "hostCancel", id });
    });
  });
const asError = (error: Json) => new Error(String(error.message ?? "The server refused."));
const hostOrError = (method: string, args: unknown) =>
  host(method, args).pipe(Effect.mapError(asError));

const decoder = <S extends Schema.Top>(schema: S) => {
  const decode = Schema.decodeUnknownEffect(Schema.toCodecJson(schema) as never) as (
    value: unknown,
  ) => Effect.Effect<S["Type"], Error>;
  return (value: unknown) => decode(value);
};

/** One of the server's own RPCs, encoded and decoded with its contract. */
const rpcOf = (tag: string) => {
  const rpc = WsRpcGroup.requests.get(tag) as unknown as Rpc.AnyWithProps | undefined;
  if (rpc === undefined) throw new Error(`No RPC ${tag}.`);
  return rpc;
};
const viaRpc = (tag: string) => {
  const rpc = rpcOf(tag);
  const encode = Schema.encodeUnknownEffect(Schema.toCodecJson(rpc.payloadSchema) as never);
  const decode = Schema.decodeUnknownEffect(
    Schema.toCodecJson(Rpc.exitSchema(rpc as never)) as never,
  ) as unknown as (value: unknown) => Effect.Effect<Exit.Exit<any, any>, Error>;
  return (input: unknown): Effect.Effect<any, any> =>
    (encode(input as never) as Effect.Effect<unknown, Error>).pipe(
      Effect.flatMap((payload) => hostOrError("rpc", { tag, payload })),
      Effect.flatMap(decode),
      Effect.flatMap((exit) => exit),
    );
};

/** A service of which the engine uses only `methods`; reading any other is a bug here. */
const partial = <Self, Shape extends object>(
  service: Context.Service<Self, Shape>,
  methods: object,
): Layer.Layer<Self> =>
  Layer.succeed(
    service,
    new Proxy(methods, {
      get: (target, key) => {
        if (key in target || typeof key === "symbol") return Reflect.get(target, key);
        // Optional members are read to see whether they are there.
        return undefined;
      },
    }) as Shape,
  );

// Host services --------------------------------------------------------------------------------

const decodeShell = decoder(Schema.NullOr(OrchestrationV2ThreadShell));
const decodeRun = decoder(Schema.NullOr(OrchestrationV2Run));
const decodeProject = decoder(Schema.NullOr(Project));
const decodeProviders = decoder(Schema.Array(ServerProvider));
const decodeRecords = decoder(
  Schema.Struct({
    messages: Schema.Array(OrchestrationV2ConversationMessage),
    turnItems: Schema.Array(OrchestrationV2TurnItem),
    providerTurns: Schema.Array(OrchestrationV2ProviderTurn),
  }),
);
const decodeSettings = decoder(ServerSettings);

const layerThreads = partial(ThreadManagement.ThreadManagementService as never, {
  getThreadShell: (threadId: string) =>
    hostOrError("threads.shell", { threadId }).pipe(Effect.flatMap(decodeShell)),
  sendToThread: (input: Json) =>
    hostOrError("threads.send", input).pipe(
      Effect.flatMap(({ run }) => decodeRun(run)),
      Effect.map((run) => ({ run })),
    ),
  waitForThread: (input: Json) =>
    hostOrError("threads.wait", input).pipe(
      Effect.flatMap(({ run, timedOut }) =>
        Effect.map(decodeRun(run), (decoded) => ({ run: decoded, timedOut })),
      ),
    ),
  getThreadRecords: (threadId: string, _fields: ReadonlyArray<string>, filter: Json) =>
    hostOrError("threads.records", { threadId, filter }).pipe(Effect.flatMap(decodeRecords)),
  interruptThread: (input: Json) => hostOrError("threads.interrupt", input),
}) as Layer.Layer<ThreadManagement.ThreadManagementService>;

const layerLaunches = partial(ThreadLaunch.ThreadLaunchService as never, {
  launch: (input: Json) =>
    hostOrError("threads.launch", input).pipe(
      Effect.map(({ threadId, runs }) => ({ threadId, projection: { runs } })),
    ),
}) as Layer.Layer<ThreadLaunch.ThreadLaunchService>;

const layerProjects = partial(ProjectService.ProjectService as never, {
  getById: (projectId: string) =>
    hostOrError("projects.byId", { projectId }).pipe(
      Effect.flatMap(decodeProject),
      Effect.map(Option.fromNullishOr),
    ),
  getByWorkspaceRoot: (workspaceRoot: string) =>
    hostOrError("projects.byWorkspaceRoot", { workspaceRoot }).pipe(
      Effect.flatMap(decodeProject),
      Effect.map(Option.fromNullishOr),
    ),
}) as Layer.Layer<ProjectService.ProjectService>;

const layerProviders = partial(ProviderRegistry.ProviderRegistry as never, {
  getProviders: hostOrError("providers", {}).pipe(
    Effect.flatMap(decodeProviders),
    Effect.catch((cause) =>
      Effect.logWarning("The provider list could not be read", cause).pipe(Effect.as([])),
    ),
  ),
}) as Layer.Layer<ProviderRegistry.ProviderRegistry>;

const issueError = (error: Json) => asError(error);
const layerIssues = partial(IssueService.IssueService as never, {
  list: viaRpc("issues.list"),
  detail: viaRpc("issues.detail"),
  create: viaRpc("issues.create"),
  comment: viaRpc("issues.comment"),
  setState: viaRpc("issues.setState"),
  projectScope: (projectId: string) =>
    host("issues.projectScope", { projectId }).pipe(Effect.mapError(issueError)),
  resolveUrl: (url: string, projectId?: string) =>
    host("issues.resolveUrl", { url, projectId }).pipe(Effect.mapError(issueError)),
}) as Layer.Layer<IssueService.IssueService>;

const layerPullRequests = partial(PullRequestService.PullRequestService as never, {
  list: viaRpc("pullRequests.list"),
  detail: viaRpc("pullRequests.detail"),
  comment: viaRpc("pullRequests.comment"),
  runAction: viaRpc("pullRequests.runAction"),
}) as Layer.Layer<PullRequestService.PullRequestService>;

const layerThreadIssues = partial(ThreadIssueService.ThreadIssueService as never, {
  link: (input: Json) => hostOrError("threads.linkIssue", input),
}) as Layer.Layer<ThreadIssueService.ThreadIssueService>;

/** Why links are off here, when a managed policy switches them off. */
let linksDisabled: string | undefined;
const decodeFailure = decoder(OrchestratorMcpFailure);
const peerFailure = (message: string) =>
  new OrchestratorMcpFailure({ code: "orchestration_error", message });

// The server holds the links and their credentials, so it makes the calls.
const layerPeers = Layer.merge(
  partial(PeerLinks.PeerLinks as never, {
    get disabled() {
      return linksDisabled;
    },
  }) as Layer.Layer<PeerLinks.PeerLinks>,
  partial(PeerMcpClient.PeerMcpClient as never, {
    call: ({ success, ...input }: Json) =>
      host("peers.call", input).pipe(
        Effect.catch((error) =>
          decodeFailure(error).pipe(
            Effect.catch(() => Effect.succeed(peerFailure(asError(error).message))),
            Effect.flatMap((failure) => Effect.fail(failure)),
          ),
        ),
        Effect.flatMap((value) =>
          decoder(success)(value).pipe(
            Effect.mapError(() =>
              peerFailure("The linked environment answered in an unexpected shape."),
            ),
          ),
        ),
      ),
  }) as Layer.Layer<PeerMcpClient.PeerMcpClient>,
);

interface Init {
  readonly dbPath: string;
  readonly workflowsDir: string;
  readonly environmentId: string;
  readonly linksDisabled: string | null;
  readonly settings: unknown;
}

let current: ServerSettings;
const settingsChanges = Effect.runSync(PubSub.unbounded<ServerSettings>());
const layerSettings = partial(ServerSettingsModule.ServerSettingsService as never, {
  getSettings: Effect.sync(() => current),
  subscribeChanges: Effect.map(PubSub.subscribe(settingsChanges), Stream.fromSubscription),
}) as Layer.Layer<ServerSettingsModule.ServerSettingsService>;

// The Rust server owns the schema. These are the connection settings of `Sqlite.setup`.
const layerSql = (dbPath: string) =>
  Layer.effectDiscard(
    Effect.gen(function* () {
      const sql = yield* SqlClient.SqlClient;
      yield* sql`PRAGMA busy_timeout = 5000;`;
      yield* sql`PRAGMA foreign_keys = ON;`;
      yield* sql`PRAGMA journal_mode = WAL;`;
      yield* sql`PRAGMA synchronous = NORMAL;`;
      yield* sql`PRAGMA temp_store = MEMORY;`;
    }),
  ).pipe(
    Layer.provideMerge(
      NodeSqliteClient.layer({ filename: dbPath, readerWorker: true, writerWorker: true }),
    ),
  );

const layerRuntime = (init: Init) =>
  WorkflowRuntime.layer.pipe(
    Layer.provide(WorkflowForge.layer),
    Layer.provideMerge(
      Layer.mergeAll(
        layerThreads,
        layerLaunches,
        layerProjects,
        layerProviders,
        layerIssues,
        layerPullRequests,
        layerThreadIssues,
        layerPeers,
        layerSettings,
        MilestoneHub.layer,
        partial(ServerConfig.ServerConfig as never, {
          workflowsDir: init.workflowsDir,
        }) as Layer.Layer<ServerConfig.ServerConfig>,
        partial(ServerEnvironment.ServerEnvironment as never, {
          getEnvironmentId: Effect.succeed(init.environmentId),
        }) as Layer.Layer<ServerEnvironment.ServerEnvironment>,
      ),
    ),
    Layer.provideMerge(layerSql(init.dbPath)),
    Layer.provideMerge(Layer.merge(NodeServices.layer, NodeCrypto.layer)),
  );

// What the Rust server asks for ----------------------------------------------------------------

const refusedRequest = (error: Workflows.WorkflowError) =>
  new WorkflowRequestError({ message: error.message });

/** `ws.ts`: the workflow RPCs. */
const handlers: Record<string, (input: any, frame: Json) => Effect.Effect<any, any, any>> = {
  "workflows.get": (input) =>
    Workflows.Workflows.pipe(
      Effect.flatMap((workflows) => workflows.get(input.runId)),
      Effect.mapError(refusedRequest),
    ),
  "workflows.about": (input) =>
    Workflows.Workflows.pipe(
      Effect.flatMap((workflows) => workflows.about(input)),
      Effect.mapError(refusedRequest),
    ),
  "workflows.answer": (input, frame) =>
    Workflows.Workflows.pipe(
      Effect.flatMap((workflows) =>
        workflows.answer(
          input.runId,
          input.name,
          {
            choice: input.choice,
            ...(input.reason === undefined ? {} : { reason: input.reason }),
          },
          frame.answeredBy,
        ),
      ),
      Effect.mapError(refusedRequest),
    ),
  "workflows.resume": (input) =>
    Workflows.Workflows.pipe(
      Effect.flatMap((workflows) => workflows.resume(input.runId)),
      Effect.mapError(refusedRequest),
    ),
  "workflows.cancel": (input) =>
    Workflows.Workflows.pipe(
      Effect.flatMap((workflows) => workflows.cancel(input.runId, input.reason)),
      Effect.mapError(refusedRequest),
    ),
  "workflows.getDefinition": () =>
    Effect.flatMap(WorkflowRuntime.WorkflowDefinitions, (definitions) => definitions.read),
  "workflows.saveDefinition": (input) =>
    Effect.flatMap(WorkflowRuntime.WorkflowDefinitions, (definitions) =>
      definitions.save(input.name, input.source),
    ),
  "workflows.deleteDefinition": (input) =>
    Effect.flatMap(WorkflowRuntime.WorkflowDefinitions, (definitions) =>
      definitions.remove(input.name),
    ),
};
const streams: Record<string, (input: any) => Stream.Stream<any, any, any>> = {
  "workflows.subscribe": (input) =>
    Stream.unwrap(
      Effect.map(Workflows.Workflows, (workflows) =>
        input.changes === true ? workflows.watch : Workflows.wholeLists(workflows.watch),
      ),
    ),
  "workflows.counts": () =>
    Stream.unwrap(Effect.map(Workflows.Workflows, (workflows) => workflows.counts)),
};

const codecs = (tag: string) => {
  const rpc = rpcOf(tag);
  const stream = RpcSchema.getStreamSchemas(rpc.successSchema);
  return {
    decode: Schema.decodeUnknownEffect(Schema.toCodecJson(rpc.payloadSchema) as never) as (
      value: unknown,
    ) => Effect.Effect<any, Error>,
    encodeExit: Schema.encodeUnknownEffect(
      Schema.toCodecJson(Rpc.exitSchema(rpc as never)) as never,
    ) as (value: unknown) => Effect.Effect<any, Error>,
    encodeValues: Schema.encodeUnknownEffect(
      Schema.toCodecJson(
        Schema.Array(Option.isSome(stream) ? stream.value.success : Schema.Any),
      ) as never,
    ) as (value: unknown) => Effect.Effect<any, Error>,
  };
};

/** `webhookRoute.ts`, for the hooks of workflows. */
const deliverHook = Effect.fn("WorkflowWorker.deliverHook")(function* (input: any) {
  const workflows = yield* Workflows.Workflows;
  const started = yield* Effect.result(workflows.deliver(input));
  if (Result.isFailure(started)) {
    if (started.failure._tag === "WorkflowInputError") {
      return {
        status: 400,
        body: { error: "invalid_request", problem: started.failure.problem },
        outcome: "invalid",
      };
    }
    if (started.failure._tag === "WorkflowHookBusyError") {
      return { status: 429, body: { error: "rate_limited" }, outcome: "rate_limited" };
    }
    yield* Effect.logWarning("Workflow hook delivery failed", { hookId: input.hookId });
    return { status: 500, body: { error: "internal_error" }, outcome: "error" };
  }
  return Option.isNone(started.success)
    ? { status: 404, body: { error: "hook_not_found" }, outcome: "not_found" }
    : { status: 202, body: { runId: started.success.value.runId }, outcome: "accepted" };
});

/** The `t3_workflow` tool, with the caller the Rust server authenticated. */
const callTool = Effect.fn("WorkflowWorker.callTool")(function* (input: any) {
  const [{ WorkflowToolkit }, { layer }, { HandlersLayer }, McpInvocationContext] =
    yield* Effect.promise(() =>
      Promise.all([
        import("#t3-server/mcp/toolkits/workflow/tools.ts"),
        import("#t3-server/mcp/toolkits/workflow/handlers.ts"),
        import("#t3-server/mcp/McpToolAccess.ts"),
        import("#t3-server/mcp/McpInvocationContext.ts"),
      ]),
    );
  const { capabilities, ...scope } = input.scope;
  return yield* Effect.gen(function* () {
    const toolkit = yield* WorkflowToolkit;
    const answered: any = yield* toolkit
      .handle("t3_workflow", input.arguments)
      .pipe(Stream.unwrap, Stream.runLast, Effect.flatMap(Effect.fromOption));
    return { isFailure: answered.isFailure === true, value: answered.encodedResult };
  }).pipe(
    Effect.provide(HandlersLayer.layer(layer) as never),
    Effect.provideService(McpInvocationContext.McpInvocationContext, {
      ...scope,
      capabilities: new Set(capabilities),
    } as never),
  ) as Effect.Effect<any, any, any>;
});

const extras: Record<string, (input: any) => Effect.Effect<any, any, any>> = {
  "hooks.deliver": deliverHook,
  "mcp.t3_workflow": callTool,
};

const defect = (cause: Cause.Cause<unknown>) => {
  const error = Cause.squash(cause);
  return error instanceof Error
    ? { name: error.name, message: error.message }
    : { name: "Error", message: String(error) };
};
const died = (value: unknown) => ({
  _tag: "Failure",
  cause: [{ _tag: "Die", defect: value }],
});

const answer = Effect.fnUntraced(function* (frame: Json) {
  const extra = extras[frame.tag];
  if (extra !== undefined) {
    const exit = yield* Effect.exit(extra(frame.payload));
    return Exit.isSuccess(exit)
      ? { _tag: "Success", value: exit.value ?? null }
      : died(defect(exit.cause));
  }
  const handler = handlers[frame.tag];
  if (handler === undefined) return died(`Unknown request tag: ${frame.tag}`);
  const codec = codecs(frame.tag);
  const input = yield* Effect.result(codec.decode(frame.payload));
  if (Result.isFailure(input)) return died(input.failure.message);
  return yield* codec.encodeExit(yield* Effect.exit(handler(input.success, frame)));
});

const follow = Effect.fnUntraced(function* (frame: Json) {
  const stream = streams[frame.tag];
  if (stream === undefined) return died(`Unknown request tag: ${frame.tag}`);
  const codec = codecs(frame.tag);
  const input = yield* Effect.result(codec.decode(frame.payload));
  if (Result.isFailure(input)) return died(input.failure.message);
  const exit = yield* stream(input.success).pipe(
    Stream.runForEachArray((values) =>
      Effect.map(codec.encodeValues(values), (encoded) => {
        send({ type: "chunk", id: frame.id, values: encoded });
      }),
    ),
    Effect.exit,
  );
  return yield* codec.encodeExit(exit);
});

// The frame loop -------------------------------------------------------------------------------

const lines = NodeReadline.createInterface({ input: process.stdin, crlfDelay: Infinity });
const queued: Array<Json> = [];
let deliver: ((frame: Json) => void) | undefined;
let finish: () => void = () => process.exit(0);
let started: ((init: Init) => void) | undefined;
const initialized = new Promise<Init>((resolve) => {
  started = resolve;
});
lines.on("line", (line) => {
  if (line.trim() === "") return;
  const frame = JSON.parse(line) as Json;
  if (frame.type === "hostResult") {
    const resolve = waiting.get(frame.id);
    waiting.delete(frame.id);
    resolve?.(frame);
  } else if (frame.type === "init") {
    started?.(frame as unknown as Init);
  } else if (frame.type === "close") {
    finish();
  } else if (deliver === undefined) {
    queued.push(frame);
  } else {
    deliver(frame);
  }
});
// The server is gone: nothing may keep running without it.
lines.on("close", () => finish());

const program = Effect.gen(function* () {
  const init = yield* Effect.promise(() => initialized);
  linksDisabled = init.linksDisabled ?? undefined;
  current = yield* decodeSettings(init.settings);
  const closed = Effect.callback<void>((resume) => {
    finish = () => resume(Effect.void);
  });
  yield* Effect.gen(function* () {
    const context = yield* Effect.context<never>();
    const running = new Map<number, Fiber.Fiber<unknown, unknown>>();
    const run = (frame: Json, effect: Effect.Effect<any, any, any>) => {
      const fiber = Effect.runForkWith(context)(
        effect.pipe(
          Effect.catchCause((cause) => Effect.succeed(died(defect(cause)))),
          Effect.map((exit) => send({ type: "exit", id: frame.id, exit })),
          Effect.ensuring(Effect.sync(() => running.delete(frame.id))),
        ) as Effect.Effect<unknown>,
      );
      running.set(frame.id, fiber as never);
    };
    const accept = (frame: Json) => {
      switch (frame.type) {
        case "call":
          return run(frame, answer(frame));
        case "subscribe":
          return run(frame, follow(frame));
        case "cancel": {
          const fiber = running.get(frame.id);
          if (fiber !== undefined) Effect.runFork(Fiber.interrupt(fiber));
          return;
        }
        case "settings":
          Effect.runFork(
            decodeSettings(frame.settings).pipe(
              Effect.tap((settings) =>
                Effect.sync(() => {
                  current = settings;
                }),
              ),
              Effect.flatMap((settings) => PubSub.publish(settingsChanges, settings)),
              Effect.catchCause((cause) =>
                Effect.logWarning("Changed settings could not be read", cause),
              ),
            ),
          );
      }
    };
    deliver = accept;
    send({ type: "ready" });
    for (const frame of queued.splice(0)) accept(frame);
    yield* closed;
  }).pipe(Effect.provide(layerRuntime(init) as Layer.Layer<never, unknown>));
});

Effect.runPromiseExit(program as Effect.Effect<void, unknown>).then((exit) => {
  if (Exit.isFailure(exit)) {
    process.stderr.write(`${Cause.pretty(exit.cause)}\n`);
    process.exit(1);
  }
  process.exit(0);
});
