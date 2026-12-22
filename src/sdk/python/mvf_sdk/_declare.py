"""Write a node as a function: its ports and config come from its signature.

    from mvf_sdk import node, Image, Result

    @node
    def inspect(image: Image, threshold: float = 0.8) -> Result:
        return Result(ok=image.mean() / 255 > threshold)

A parameter annotated ``Image``, ``Tensor``, ``Result`` or ``dict`` is an input port with the
parameter's name. Every other parameter is config. The return annotation names the outputs:
``Image`` (port ``image``), ``Tensor`` (port ``tensor``), ``Result`` or ``dict`` (port ``result``),
or a ``tuple`` of them. A generator function without inputs is a source.

Do not call a serve function: ``mvf`` imports the file and serves the decorated node.
"""
from . import ElementType, MediaType, Output, _ELEMENT_SIZE, _NUMPY_DTYPE

__all__ = ["node", "Image", "Result", "Tensor"]

_registered = []


class Image:
    """An 8-bit image: ``data`` holds ``height * width * channels`` bytes (or a numpy array)."""

    def __init__(self, data, width=None, height=None, channels=1):
        shape = getattr(data, "shape", None)
        if width is None and shape is not None and len(shape) in (2, 3):
            height, width = shape[0], shape[1]
            channels = shape[2] if len(shape) == 3 else 1
        self.data = data
        if width is None:
            self.shape = (memoryview(data).nbytes,)
        else:
            self.shape = (height, width, channels)

    def numpy(self):
        """The pixels as a numpy array, without a copy."""
        import numpy as np
        return np.frombuffer(memoryview(self.data).cast("B"), dtype="u1").reshape(self.shape)

    def mean(self):
        view = memoryview(self.data).cast("B")
        return sum(view) / len(view) if len(view) else 0.0

    def _output(self):
        view = memoryview(self.data)
        view = view.cast("B") if view.c_contiguous else view.tobytes()
        media = MediaType.IMAGE if len(self.shape) == 3 else MediaType.BLOB
        return Output(view, media, ElementType.UINT8, self.shape)


class Tensor:
    """A typed tensor. ``data`` is a numpy array, or bytes with ``element_type`` and ``shape``."""

    def __init__(self, data, element_type=None, shape=None):
        if element_type is None:
            kind = "{}{}".format(data.dtype.kind, data.dtype.itemsize)
            element_type = next(e for e, d in _NUMPY_DTYPE.items() if d == kind)
            shape = data.shape
        self.data = data
        self.element_type = element_type
        self.shape = tuple(shape)

    def numpy(self):
        import numpy as np
        view = memoryview(self.data).cast("B")
        return np.frombuffer(view, dtype=_NUMPY_DTYPE[self.element_type]).reshape(self.shape)

    def _output(self):
        view = memoryview(self.data)
        view = view.cast("B") if view.c_contiguous else view.tobytes()
        assert len(view) % _ELEMENT_SIZE[self.element_type] == 0
        return Output(view, MediaType.TENSOR, self.element_type, self.shape)


class Result(dict):
    """A JSON object passed between nodes; fields are also attributes."""

    def __getattr__(self, name):
        try:
            return self[name]
        except KeyError:
            raise AttributeError(name)


_PORT_TYPES = {Image: "frame", Tensor: "tensor", Result: "json", dict: "json"}
_OUTPUT_NAMES = {Image: "image", Tensor: "tensor", Result: "result", dict: "result"}
_CONFIG_TYPES = {float: "number", int: "integer", str: "string", bool: "boolean"}


def node(function):
    """Declare ``function`` as this file's node."""
    _registered.append(function)
    return function


def _describe(function):
    # Only a node that is described or served this way pays for these imports.
    import inspect
    import typing

    hints = typing.get_type_hints(function)
    inputs, config = [], {}
    for name, parameter in inspect.signature(function).parameters.items():
        annotation = hints.get(name)
        if annotation in _PORT_TYPES:
            inputs.append({"name": name, "type": _PORT_TYPES[annotation],
                           "required": parameter.default is inspect.Parameter.empty})
            continue
        required = parameter.default is inspect.Parameter.empty
        kind = _CONFIG_TYPES.get(annotation) or _CONFIG_TYPES.get(type(parameter.default))
        if kind is None:
            raise TypeError(
                "parameter `{}`: annotate it with Image, Tensor, Result or dict (an input), or "
                "float, int, str or bool (config)".format(name))
        config[name] = {"type": kind, "required": required}
        if not required:
            config[name]["default"] = parameter.default

    source = inspect.isgeneratorfunction(function)
    returned = hints.get("return")
    if source:
        if inputs:
            raise TypeError("a source (a generator) has no inputs")
        outputs = [{"name": "image", "type": "frame"}]
    else:
        if returned in (None, type(None)):
            kinds = []
        elif typing.get_origin(returned) is tuple:
            kinds = list(typing.get_args(returned))
        else:
            kinds = [returned]
        outputs = []
        for kind in kinds:
            if kind not in _OUTPUT_NAMES:
                raise TypeError("the return annotation must be Image, Tensor, Result, dict, a tuple "
                                "of them, or None")
            outputs.append({"name": _OUTPUT_NAMES[kind], "type": _PORT_TYPES[kind]})
        if sum(o["type"] != "json" for o in outputs) > 1 or sum(o["type"] == "json" for o in outputs) > 1:
            raise TypeError("a node returns at most one image or tensor and one Result")
    return {"source": source, "inputs": inputs, "outputs": outputs, "config": config}
