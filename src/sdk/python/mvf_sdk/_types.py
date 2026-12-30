"""Payload types of events: a Python type as the JSON Schema `mvf check` compares, and a payload
as the type a handler asks for."""
import collections.abc
import dataclasses
import inspect
import typing

_SIMPLE = {str: "string", int: "integer", float: "number", bool: "boolean", type(None): "null"}


def of_handler(function):
    """The declared types of a handler's parameter and of what it returns (None when absent)."""
    hints = typing.get_type_hints(function)
    answer = hints.pop("return", None)
    parameters = list(inspect.signature(function).parameters)
    payload = hints.get(parameters[0]) if parameters else None
    return payload, None if answer is type(None) else answer


def schema(kind, sent):
    """`kind` as JSON Schema, or None when it says nothing. What is sent always has every field;
    what is taken needs only those without a default."""
    if kind is None or kind is typing.Any:
        return None
    if kind in _SIMPLE:
        return {"type": _SIMPLE[kind]}
    origin, arguments = typing.get_origin(kind), typing.get_args(kind)
    if origin is typing.Literal:
        return {"enum": list(arguments)}
    if origin is typing.Union or type(kind).__name__ == "UnionType":
        parts = [schema(a, sent) for a in arguments]
        if all(p is not None and set(p) == {"type"} and isinstance(p["type"], str) for p in parts):
            return {"type": [p["type"] for p in parts]}
        return None
    if kind is list or origin in (list, collections.abc.Sequence):
        items = schema(arguments[0], sent) if arguments else None
        return {"type": "array"} if items is None else {"type": "array", "items": items}
    if kind is dict or origin in (dict, collections.abc.Mapping):
        return {"type": "object"}
    if dataclasses.is_dataclass(kind):
        fields = dataclasses.fields(kind)
        missing = dataclasses.MISSING
        required = [f.name for f in fields
                    if sent or (f.default is missing and f.default_factory is missing)]
    elif isinstance(kind, type) and issubclass(kind, dict) and hasattr(kind, "__required_keys__"):
        fields = None
        required = sorted(kind.__required_keys__)
    else:
        return None
    hints = typing.get_type_hints(kind)
    names = [f.name for f in fields] if fields is not None else list(hints)
    properties = {name: schema(hints[name], sent) or {} for name in names}
    return {"type": "object", "properties": properties, "required": required}


def build(kind, value):
    """`value` as a handler annotated with `kind` wants it: dataclasses are made, members it does
    not name are left out, and anything else passes as it came."""
    if isinstance(kind, type) and dataclasses.is_dataclass(kind) and isinstance(value, dict):
        hints = typing.get_type_hints(kind)
        return kind(**{f.name: build(hints[f.name], value[f.name])
                       for f in dataclasses.fields(kind) if f.init and f.name in value})
    if typing.get_origin(kind) is list and isinstance(value, list) and typing.get_args(kind):
        return [build(typing.get_args(kind)[0], item) for item in value]
    return value
