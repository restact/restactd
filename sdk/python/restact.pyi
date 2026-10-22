"""Types for the names the REST:ACT Python runner provides to a verb script.

The runner is monty, a small Python interpreter, so these names need no import: the verb file uses
`log`, `compose`, `publish`, `obj` and `caller` directly. This stub exists so an editor knows them.
`__builtins__.pyi` re-exports them as builtins for Pyright and Pylance.

Property values and verb input are strings. Convert numbers and structures with `str()` and
`json.dumps()`, and read them back with `int()` and `json.loads()`. A call the host refuses raises
`RuntimeError`.

Arguments are positional only: the runner ignores keyword arguments, so `compose("x", input="y")`
sends an empty input. An argument that is not a string becomes "" at runtime.

The script defines the entry point itself: `def invoke(input): ...`, returning a string, bytes,
None, or a value that is sent as JSON.
"""

from typing import Optional

def log(message: str, /) -> None:
    """Write one line to the host log at info level."""
    ...

def compose(verb: str, input: str = "", /) -> str:
    """Call another verb by path and name, such as "docs/a:summarize", and return its output text."""
    ...

def publish(topic: str, name: str, data: str = "", /) -> None:
    """Publish an event on a topic. The verb needs the event grant."""
    ...

class ObjShape:
    """The names of the properties, children and verbs of one object."""

    properties: list[str]
    """Names of the object's stored properties that the caller can read."""
    children: list[str]
    """Full paths of the object's direct children that the caller can read."""
    verbs: list[str]
    """Names of the verbs bound to the object."""

class Obj:
    """The data of the object the verb is bound to, and of other objects the caller can reach.

    The verb needs the object grant."""

    def get(self, name: str, /) -> Optional[str]:
        """Read a property of the bound object. Returns None if it is absent or not readable."""
        ...

    def get_at(self, path: str, name: str, /) -> Optional[str]:
        """Read a property of another object. Returns None if it is absent or not readable."""
        ...

    def set(self, name: str, value: str, /) -> None:
        """Write a property of the bound object. Raises if the caller may not write it."""
        ...

    def set_at(self, path: str, name: str, value: str, /) -> None:
        """Write a property of another object. Raises if the caller may not write it."""
        ...

    def shape(self, /) -> ObjShape:
        """List the property, child and verb names of the bound object."""
        ...

    def shape_at(self, path: str, /) -> ObjShape:
        """List the property, child and verb names of another object."""
        ...

class Caller:
    """Who is calling. It needs no grant."""

    def subject(self, /) -> Optional[str]:
        """The caller's id, or None when the caller is anonymous."""
        ...

    def is_anonymous(self, /) -> bool:
        """True when the caller has no credential."""
        ...

    def roles(self, /) -> list[str]:
        """The caller's roles."""
        ...

    def scopes(self, /) -> list[str]:
        """The caller's token scopes."""
        ...

    def groups(self, /) -> list[str]:
        """The caller's groups."""
        ...

    def claim(self, name: str, /) -> Optional[str]:
        """One scalar claim from the caller's token, or None when it is not there."""
        ...

obj: Obj
caller: Caller
