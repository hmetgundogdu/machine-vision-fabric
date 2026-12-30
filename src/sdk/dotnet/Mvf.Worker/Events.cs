using System.Collections.Concurrent;
using System.Text.Json.Nodes;

namespace Mvf.Worker;

/// <summary>The host refused what was published or asked, or the node asked could not answer.</summary>
public sealed class EventRefusedException(string message) : Exception(message);

/// <summary>An answer that is still on its way (see <see cref="Events.Request"/>).</summary>
public sealed class Pending
{
    private readonly ManualResetEventSlim _answered = new();
    private readonly long _deadline;
    private JsonNode? _answer;

    internal Pending(long number, TimeSpan timeout)
    {
        Number = number;
        _deadline = Environment.TickCount64 + (long)timeout.TotalMilliseconds;
    }

    internal long Number { get; }

    internal bool Stale => Environment.TickCount64 >= _deadline;

    /// <summary>Whether <see cref="Result"/> would return (or throw) without waiting.</summary>
    public bool Done => _answered.IsSet || Stale;

    /// <summary>
    /// Waits for the answer, at most until the timeout it was made with. It never holds a frame:
    /// inside a classify, transform or analyze callback it throws unless <see cref="Done"/>.
    /// </summary>
    /// <exception cref="TimeoutException">No answer came in time.</exception>
    /// <exception cref="EventRefusedException">The host or the other node said no.</exception>
    public JsonNode? Result()
    {
        if (!Done && Events.InFrame)
        {
            throw new InvalidOperationException("waiting here would hold the frame; check Done first");
        }

        var left = Math.Max(0, _deadline - Environment.TickCount64);
        if (!_answered.Wait(TimeSpan.FromMilliseconds(left)))
        {
            Events.Forget(Number);
            throw new TimeoutException("no answer in time");
        }

        if (_answer?["ok"]?.GetValue<bool>() != true)
        {
            throw new EventRefusedException(_answer?["error"]?.GetValue<string>() ?? "refused");
        }

        return (_answer["payload"] ?? _answer["outcomes"])?.DeepClone();
    }

    internal void Answer(JsonNode answer)
    {
        _answer = answer;
        _answered.Set();
    }
}

/// <summary>
/// Typed events between the nodes of a line (docs/project.md, "Events"): publish, subscribe,
/// request. Subscribe before calling a <c>WorkerModule.Run*</c> method.
/// </summary>
public static class Events
{
    private static readonly ConcurrentDictionary<string, Func<JsonNode?, JsonNode?>> Handlers = new();
    private static readonly ConcurrentDictionary<long, Pending> Waiting = new();
    private static long _numbers;
    private static readonly ConcurrentDictionary<(string What, string Topic), string> Types = new();

    [ThreadStatic]
    private static bool _inFrame;

    internal static bool InFrame
    {
        get => _inFrame;
        set => _inFrame = value;
    }

    // The host says it answers publishes when the node has topics.
    private static bool Host => Environment.GetEnvironmentVariable("MVF_EVENTS") == "1";

    internal static bool TakesPart => !Handlers.IsEmpty || Host;

    internal static IEnumerable<string> Subscribed => Handlers.Keys.Order(StringComparer.Ordinal);

    /// <summary>
    /// Declares, as JSON Schema, what this node publishes or asks on a topic, for
    /// <c>mvf check</c> to compare with it. Call before a <c>WorkerModule.Run*</c> method.
    /// </summary>
    public static void Publishes(string topic, JsonNode schema) => Types[("publishes", topic)] = schema.ToJsonString();

    /// <summary>Declares what this node's handler of a topic takes.</summary>
    public static void Expects(string topic, JsonNode schema) => Types[("expects", topic)] = schema.ToJsonString();

    /// <summary>Declares what this node's handler of a <c>request</c> topic answers.</summary>
    public static void Replies(string topic, JsonNode schema) => Types[("replies", topic)] = schema.ToJsonString();

    /// <summary>Adds the declared types to a node's declaration.</summary>
    internal static void Describe(JsonNode declaration)
    {
        foreach (var group in Types.GroupBy(t => t.Key.What))
        {
            declaration[group.Key] = new JsonObject(group.Select(t =>
                KeyValuePair.Create(t.Key.Topic, JsonNode.Parse(t.Value))));
        }
    }

    /// <summary>
    /// Registers the handler of a topic the project lists this node under. Handlers run one at a
    /// time on a thread of their own, beside the module's callbacks. For a <c>request</c> topic
    /// what the handler returns is the answer, and what it throws reaches the one who asked.
    /// </summary>
    public static void Subscribe(string topic, Func<JsonNode?, JsonNode?> handler)
    {
        if (!Handlers.TryAdd(topic, handler))
        {
            throw new ArgumentException($"topic `{topic}` already has a handler");
        }
    }

    /// <inheritdoc cref="Subscribe(string, Func{JsonNode?, JsonNode?})"/>
    public static void Subscribe(string topic, Action<JsonNode?> handler) =>
        Subscribe(topic, payload =>
        {
            handler(payload);
            return (JsonNode?)null;
        });

    /// <summary>Publishes on a declared topic. It never waits for whoever reads. At most 4 KiB.</summary>
    public static void Publish(string topic, JsonNode? payload) => Say(Message(topic, payload));

    /// <summary>
    /// Publishes, and says for each subscriber whether its mailbox took the message:
    /// <c>accepted</c>, <c>full</c> or <c>unavailable</c>.
    /// </summary>
    public static Pending PublishConfirmed(string topic, JsonNode? payload, TimeSpan? timeout = null)
    {
        var pending = Expect(timeout ?? TimeSpan.FromSeconds(1));
        var message = Message(topic, payload);
        message["ack"] = pending.Number;
        Say(message);
        return pending;
    }

    /// <summary>Asks the one subscriber of a <c>request</c> topic. Returns at once.</summary>
    public static Pending Request(string topic, JsonNode? payload, TimeSpan? timeout = null)
    {
        var limit = timeout ?? TimeSpan.FromSeconds(1);
        var pending = Expect(limit);
        var message = Message(topic, payload);
        message["request"] = pending.Number;
        message["timeoutMs"] = Math.Max(1, (long)limit.TotalMilliseconds);
        Say(message);
        return pending;
    }

    internal static void Forget(long number) => Waiting.TryRemove(number, out _);

    private static JsonObject Message(string topic, JsonNode? payload) =>
        new() { ["topic"] = topic, ["payload"] = payload?.DeepClone() };

    private static Pending Expect(TimeSpan timeout)
    {
        if (!Host)
        {
            throw new EventRefusedException("this `mvf` does not answer events: it needs a newer version");
        }

        foreach (var (number, old) in Waiting)
        {
            if (old.Stale)
            {
                Forget(number);
            }
        }

        var pending = new Pending(Interlocked.Increment(ref _numbers), timeout);
        Waiting[pending.Number] = pending;
        return pending;
    }

    private static void Say(JsonObject message)
    {
        var text = message.ToJsonString();
        if (text.Length > 4096)
        {
            throw new ArgumentException("an event payload is at most 4 KiB");
        }

        WorkerModule.Log(text, "event");
    }

    internal static void Answered(JsonNode answer)
    {
        if (answer["reply"] is { } number && Waiting.TryRemove(number.GetValue<long>(), out var pending))
        {
            pending.Answer(answer);
        }
    }

    private static void Respond(long number, string member, JsonNode? value)
    {
        var answer = new JsonObject { ["respond"] = number, [member] = value };
        if (answer.ToJsonString().Length > 4096)
        {
            answer = new JsonObject { ["respond"] = number, ["error"] = "the answer is over 4 KiB" };
        }

        WorkerModule.Log(answer.ToJsonString(), "event");
    }

    /// <summary>Runs one delivered message through its handler and says it is done.</summary>
    internal static void Handle(JsonNode message)
    {
        var topic = message["topic"]?.GetValue<string>() ?? "";
        var number = message["request"]?.GetValue<long>();
        try
        {
            if (!Handlers.TryGetValue(topic, out var handler))
            {
                WorkerModule.Log($"no handler for topic `{topic}`", "warn");
            }
            else
            {
                var value = handler(message["payload"]?.DeepClone());
                if (number is { } asked)
                {
                    Respond(asked, "payload", value?.DeepClone());
                }
            }
        }
        catch (Exception e)
        {
            WorkerModule.Log($"handler of `{topic}` failed: {e.Message}", "error");
            if (number is { } asked)
            {
                Respond(asked, "error", e.Message.Length > 500 ? e.Message[..500] : e.Message);
            }
        }
        finally
        {
            WorkerModule.Log("", "event-done");
        }
    }
}
