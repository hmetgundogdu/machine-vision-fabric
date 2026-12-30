// Sample node without ports: it takes part in events only (docs/project.md, "Events"). The runtime
// tests drive it; the .NET twin is src/sdk/dotnet/examples/EventNode.
//
// Topics: `recipe.get` (a request it answers), `part.seen` (on which it asks `host.ask` and
// publishes what came of it on `part.echo`).

#include "mvf/sdk.hpp"

using namespace mvf;

int main() {
    subscribe("recipe.get", [](const json& asked) {
        if (asked.value("name", std::string()) != "m") throw std::runtime_error("no such recipe");
        return json{{"thread", "M8"}};
    });
    subscribe("part.seen", [](const json& part) {
        json echo = {{"n", part.value("n", 0)}};
        try {
            echo["answer"] = request("host.ask", {{"n", echo["n"]}}, std::chrono::seconds(10)).result();
        } catch (const EventRefused& refused) {
            echo["refused"] = refused.what();
        }
        const json taken = publish_confirmed("part.echo", echo, std::chrono::seconds(10)).result();
        publish("part.done", {{"n", echo["n"]}, {"taken", taken}});
    });
    declare_expects("part.seen", {{"type", "object"}, {"properties", {{"n", {{"type", "integer"}}}}}});
    declare_replies("recipe.get", {{"type", "object"}, {"required", {"thread"}}});
    ModuleHooks hooks;
    hooks.on_start = [] { publish("node.up", {{"sdk", "cpp"}}); };
    hooks.on_configure = [](const json& config) { publish("node.configured", config); };
    return run_events("cpp.event-node", hooks);
}
