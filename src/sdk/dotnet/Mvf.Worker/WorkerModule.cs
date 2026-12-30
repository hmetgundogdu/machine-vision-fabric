using System.Collections.Concurrent;
using System.Text.Json.Nodes;

namespace Mvf.Worker;

/// <summary>
/// Runs a worker module: the engine launches the executable and drives it over stdio, with payloads
/// in the shared-memory arena at MVF_ARENA_PATH. Speaks protocol v2 (binary frames) when the engine
/// starts it: binary frames on stdio.
/// See protocol/README.md and protocol/worker-v2.md. Local only: no network.
/// </summary>
public static class WorkerModule
{
    private static readonly Lazy<IWire> CurrentWire = new(() => new V2Wire());

    /// <summary>
    /// Emits a diagnostic log line to the engine: under v2 a JSON line on stderr, under v1 a
    /// <c>log</c> message. Safe from any callback: the loop is single-threaded.
    /// </summary>
    public static void Log(string message, string level = "info") => CurrentWire.Value.Log(level, message);

    /// <summary>Runs a classifier: frame in, classification out.</summary>
    public static int RunClassifier(string moduleId, Func<Payload, FrameMeta, Classification> classify,
        ModuleHooks? hooks = null)
    {
        hooks ??= new ModuleHooks();
        var writable = hooks.OnCheckpoint is not null || hooks.OnRestore is not null;
        return Serve(moduleId, "classifier", writable, hooks, (request, input, _, reply) =>
            reply.Classification = classify(input, request.Meta));
    }

    /// <summary>Runs a processor (transformer): frame in, a new frame out, or null to drop it.</summary>
    public static int RunProcessor(string moduleId, Func<Payload, FrameMeta, Output?> transform,
        ModuleHooks? hooks = null) =>
        Serve(moduleId, "processor", true, hooks ?? new ModuleHooks(), (request, input, arena, reply) =>
        {
            if (transform(input, request.Meta) is { } output)
            {
                WriteFrame(arena, request, output, reply);
            }
            else
            {
                reply.Frame = FrameOutcome.Dropped;
            }
        });

    /// <summary>Runs an analyzer: frame in, any of a derived frame, a classification and JSON out.</summary>
    public static int RunAnalyzer(string moduleId, Func<Payload, FrameMeta, AnalysisResult> analyze,
        ModuleHooks? hooks = null) =>
        Serve(moduleId, "analyzer", true, hooks ?? new ModuleHooks(), (request, input, arena, reply) =>
        {
            var result = analyze(input, request.Meta);
            reply.Frame = FrameOutcome.Dropped;
            if (result.Frame is { } frame)
            {
                WriteFrame(arena, request, frame, reply);
            }

            reply.Classification = result.Classification;
            reply.Value = result.Value;
        });

    /// <summary>
    /// Runs a node without ports: it takes part in events only (<see cref="Events"/>).
    /// <c>hooks.OnStart</c> runs once, after the connection is up; it has to return.
    /// </summary>
    public static int RunEvents(string moduleId, ModuleHooks? hooks = null) =>
        Serve(moduleId, "analyzer", false, hooks ?? new ModuleHooks(), (_, _, _, _) =>
            throw new InvalidOperationException("a node without ports handles no frames"), portless: true);

    private static string Declaration(string capability) => capability switch
    {
        "events" => """{"inputs":[],"outputs":[]}""",
        "classifier" => """{"inputs":[{"name":"frame","type":"frame"}],"outputs":[{"name":"class","type":"classification"}]}""",
        "processor" => """{"inputs":[{"name":"frame","type":"frame"}],"outputs":[{"name":"image","type":"frame"}]}""",
        _ => """{"inputs":[{"name":"frame","type":"frame"}],"outputs":[{"name":"image","type":"frame"},{"name":"class","type":"classification"},{"name":"result","type":"json"}]}""",
    };

    private static void WriteFrame(Arena arena, Request request, Output output, Reply reply)
    {
        if (request.Out < 0)
        {
            throw new InvalidOperationException("execute is missing its output slot");
        }

        arena.Write(request.Out, output, request.Capacity);
        reply.Frame = FrameOutcome.Written;
        reply.Offset = request.Out;
    }

    private static int Serve(string moduleId, string capability, bool writable, ModuleHooks hooks,
        Action<Request, Payload, Arena, Reply> execute, bool portless = false)
    {
        // `MVF_DESCRIBE=1`: print the node's ports for `mvf check` and exit without serving.
        if (Environment.GetEnvironmentVariable("MVF_DESCRIBE") == "1")
        {
            var declaration = JsonNode.Parse(Declaration(portless ? "events" : capability))!;
            var subscribed = Events.Subscribed.Select(t => (JsonNode?)JsonValue.Create(t)).ToArray();
            if (subscribed.Length > 0)
            {
                declaration["subscribes"] = new JsonArray(subscribed);
            }

            Events.Describe(declaration);
            Console.Out.WriteLine(declaration.ToJsonString());
            return 0;
        }

        var path = Environment.GetEnvironmentVariable("MVF_ARENA_PATH");
        if (string.IsNullOrEmpty(path))
        {
            Console.Error.WriteLine("MVF_ARENA_PATH is not set — the shared-memory data plane is required.");
            return 1;
        }

        using var arena = new Arena(path, writable);
        var wire = CurrentWire.Value;
        var mail = Events.TakesPart;
        var features = new List<string>();
        if (mail)
        {
            features.Add("events");
        }

        if (portless || hooks.OnConfigure is not null)
        {
            features.Add("configure");
        }

        Func<Request?> next;
        if (hooks.OnStart is { } start)
        {
            wire.Hello(moduleId, capability, ready: false, features);
            next = Requests(wire, mail); // warmup may publish and ask
            start();
            wire.Ready(moduleId);
        }
        else
        {
            wire.Hello(moduleId, capability, ready: true, features);
            next = Requests(wire, mail);
        }

        var reply = new Reply();
        var payload = new Payload();
        try
        {
            while (next() is { } request)
            {
                if (request.Type == RequestType.Shutdown)
                {
                    break;
                }

                try
                {
                    switch (request.Type)
                    {
                        case RequestType.Execute:
                            reply.Reset();
                            arena.Read(request.Input, payload);
                            Events.InFrame = true;
                            try
                            {
                                execute(request, payload, arena, reply);
                            }
                            finally
                            {
                                Events.InFrame = false;
                            }


                            wire.Result(request, reply);
                            break;
                        case RequestType.Checkpoint:
                            if (hooks.OnCheckpoint?.Invoke() is { } state)
                            {
                                if (request.Out < 0)
                                {
                                    throw new InvalidOperationException("checkpoint is missing its state slot");
                                }

                                arena.Write(request.Out, state, request.Capacity);
                                wire.State(request, empty: false);
                            }
                            else
                            {
                                wire.State(request, empty: true);
                            }

                            break;
                        case RequestType.Restore:
                            arena.Read(request.Input, payload);
                            hooks.OnRestore?.Invoke(payload);
                            wire.Restored(request);
                            break;
                        case RequestType.Configure:
                            hooks.OnConfigure?.Invoke(JsonNode.Parse(request.Body));
                            wire.Configured(request);
                            break;
                        case RequestType.Invalid:
                            throw new InvalidOperationException(request.Problem);
                    }
                }
                catch (Exception e) when (e is not ProtocolException)
                {
                    wire.Error(request, e.Message);
                }
            }
        }
        catch (ProtocolException e)
        {
            Console.Error.WriteLine(e.Message);
            return 1;
        }

        return 0;
    }

    /// <summary>
    /// The engine's requests. A node that takes part in events is read by a thread of its own, so
    /// that mail and answers arrive also while a request is being handled.
    /// </summary>
    private static Func<Request?> Requests(IWire wire, bool mail)
    {
        if (!mail)
        {
            var only = new Request();
            return () => wire.Next(only) ? only : null;
        }

        var requests = new BlockingCollection<(Request?, Exception?)>();
        var inbox = new BlockingCollection<JsonNode>();
        Background("mvf-read", () =>
        {
            try
            {
                // The engine sends one request at a time, so one object is enough.
                var request = new Request();
                while (wire.Next(request))
                {
                    if (wire.Delivered is not { } body)
                    {
                        requests.Add((request, null));
                        if (request.Type == RequestType.Shutdown)
                        {
                            return;
                        }
                    }
                    else if (JsonNode.Parse(body) is { } message)
                    {
                        if (message["reply"] is null)
                        {
                            inbox.Add(message);
                        }
                        else
                        {
                            Events.Answered(message);
                        }
                    }
                }

                requests.Add((null, null));
            }
            catch (Exception e)
            {
                requests.Add((null, e));
            }
        });
        Background("mvf-events", () =>
        {
            foreach (var message in inbox.GetConsumingEnumerable())
            {
                Events.Handle(message);
            }
        });
        return () =>
        {
            var (request, failed) = requests.Take();
            return failed is null ? request : throw failed;
        };
    }

    private static void Background(string name, ThreadStart work) =>
        new Thread(work) { IsBackground = true, Name = name }.Start();
}
