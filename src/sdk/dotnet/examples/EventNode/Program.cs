// Sample node without ports: it takes part in events only (docs/project.md, "Events"). The runtime
// tests drive it; the .NET twin of src/sdk/cpp/examples/event_node.cpp.
//
// Topics: `recipe.get` (a request it answers), `part.seen` (on which it asks `host.ask` and
// publishes what came of it on `part.echo`).

using System.Text.Json.Nodes;
using Mvf.Worker;

Events.Subscribe("recipe.get", asked =>
    asked?["name"]?.GetValue<string>() == "m"
        ? new JsonObject { ["thread"] = "M8" }
        : throw new InvalidOperationException("no such recipe"));

Events.Subscribe("part.seen", part =>
{
    var n = part?["n"]?.GetValue<int>() ?? 0;
    var echo = new JsonObject { ["n"] = n };
    try
    {
        echo["answer"] = Events.Request("host.ask", new JsonObject { ["n"] = n }, TimeSpan.FromSeconds(10)).Result();
    }
    catch (EventRefusedException refused)
    {
        echo["refused"] = refused.Message;
    }

    var taken = Events.PublishConfirmed("part.echo", echo, TimeSpan.FromSeconds(10)).Result();
    Events.Publish("part.done", new JsonObject { ["n"] = n, ["taken"] = taken });
});

Events.Expects("part.seen", JsonNode.Parse("""{"type":"object","properties":{"n":{"type":"integer"}}}""")!);
Events.Replies("recipe.get", JsonNode.Parse("""{"type":"object","required":["thread"]}""")!);

return WorkerModule.RunEvents("dotnet.event-node", new ModuleHooks
{
    OnStart = () => Events.Publish("node.up", new JsonObject { ["sdk"] = "dotnet" }),
    OnConfigure = config => Events.Publish("node.configured", config),
});
