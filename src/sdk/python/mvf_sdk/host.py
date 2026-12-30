"""Runs the ``@node`` of a file: ``python -m mvf_sdk.host main.py [--describe]``."""
import importlib.util
import json
import os
import sys
import typing

from . import (MediaType, NodeOutput, _declared_types, _handlers, run_node, run_source,
               source_frame)
from ._declare import Image, Result, Tensor, _describe, _registered


def load(path):
    """Imports ``path`` and returns its one node."""
    directory = os.path.dirname(os.path.abspath(path))
    sys.path.insert(0, directory)
    spec = importlib.util.spec_from_file_location("__mvf_node__", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    if len(_registered) != 1:
        raise RuntimeError("{}: expected exactly one @node function, found {}".format(
            path, len(_registered)))
    return _registered[0]


def _input(kind, payload):
    if kind is Image:
        shape = payload.shape
        if len(shape) == 3:
            return Image(payload.memory, shape[1], shape[0], shape[2])
        return Image(payload.memory)
    return Tensor(payload.memory, payload.element_type, payload.shape)


def _node_output(value, outputs):
    if value is None:
        return None
    values = value if isinstance(value, tuple) else (value,)
    result = NodeOutput()
    for item in values:
        if isinstance(item, (Image, Tensor)):
            result.frame = item._output()
        elif isinstance(item, dict):
            result.value = dict(item)
        else:
            raise TypeError("the node returned {}, not what it declares".format(type(item).__name__))
    return result


def serve(function, module_id):
    description = _describe(function)
    hints = typing.get_type_hints(function)
    config = {}
    # A node without ports is never executed: its function runs once, with the config, as setup.
    resident = not (description["source"] or description["inputs"] or description["outputs"])
    set_up = []

    def on_configure(new):
        unknown = [k for k in new if k not in description["config"]]
        if unknown:
            raise ValueError("unknown config: {}".format(", ".join(unknown)))
        config.clear()
        config.update(new)
        if resident and not set_up:
            set_up.append(True)
            function(**config)

    if description["source"]:
        frames = []

        def produce():
            if not frames:
                frames.append(function(**config))
            item = next(frames[0], None)
            if item is None:
                return None
            return source_frame(item._output())

        run_source(module_id, produce, on_configure=on_configure)
        return

    def handle(inputs):
        arguments = dict(config)
        for port in description["inputs"]:
            name, kind = port["name"], hints[port["name"]]
            if port["type"] == "json":
                value = inputs.values.get(name)
                if value is None:
                    continue
                arguments[name] = Result(value) if kind is Result else value
            elif inputs.frame is not None:
                arguments[name] = _input(kind, inputs.frame)
        return _node_output(function(**arguments), description["outputs"])

    run_node(module_id, handle, on_configure=on_configure)


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    path = os.path.abspath(argv[0])
    if "--describe" in argv:
        # Only the declaration goes to stdout; whatever the node prints goes to stderr.
        out, sys.stdout = sys.stdout, sys.stderr
        description = _describe(load(path))
        description["subscribes"] = sorted(_handlers)
        description.update(_declared_types())
        sys.stdout = out
        print(json.dumps(description))
        return
    project = os.environ.get("MVF_PROJECT_DIR")
    if project:
        os.chdir(project)  # config paths are relative to the project
    serve(load(path), os.environ.get("MVF_NODE_ID", "node"))


if __name__ == "__main__":
    # Run through the imported package, so the node's `@node` registers in the same module.
    from mvf_sdk.host import main as run

    run()
