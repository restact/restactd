"""Types for the names the REST:ACT Python runner provides to a verb script.

The runner is monty, a small Python interpreter, so these names need no import: the verb file uses
`log`, `api_root`, `compose`, `compose_limited`, `publish`, `publish_ephemeral`, `obj`, `llm`, `caller`, `request` and `response` directly. This stub exists so an editor knows them.
`__builtins__.pyi` re-exports them as builtins for Pyright and Pylance.

Property values are typed (`PropertyValue`): a `str` reads back as the same `str`, so the string "5" is not
the int 5, and anything else is stored as JSON. Narrow what `obj.get` returns before you use it. Verb
input, compose and publish text, and a query predicate's value are strings. A call the host refuses
raises `RuntimeError`.

Every call except `log` takes its arguments by position or by keyword, and a non-string where a
string is expected raises a catchable error (code `invalid-input`) before the host sees the call.
`log` takes its one argument by position and writes a non-string as JSON text. `llm.complete`
accepts its one dict by position or as `req=`; the stub declares it by position only, under the
name `request`.

The script defines the entry point itself: `def invoke(input): ...`, returning a string, bytes,
None, or a value that is sent as JSON.

A verb deployed with `http=true` may define `def handle(input): ...` instead, and the runner calls
it in place of `invoke`. `handle` returns a dict whose keys are only `status` (an int), `headers`
(a dict of str to str) and `body` (what `invoke` may return), or None, which counts as `{}`. Any
other key, such as `status_code`, or any other return type is a 500 `invalid-verb-response`. Header
names match case-insensitively, and `content-type` sets the content type. A member left out, or None, keeps
what earlier `response` calls set; a member returned replaces it. A refusal by one of those calls
is final, even when the script catches it. A verb not deployed with `http=true` never has `handle`
called, so an existing function of that name keeps working.
"""

from typing import Literal, Mapping, NamedTuple, NotRequired, Optional, Sequence, TypedDict, Union, overload

PropertyValue = Union[str, int, float, bool, Sequence[Optional["PropertyValue"]], Mapping[str, Optional["PropertyValue"]]]
"""A property value: a `str`, or a JSON value. The runner refuses None as the value itself, a tuple, a set, bytes,
a dict with a non-`str` key, nan, inf and an int of 2**53 or more in magnitude. None is allowed inside a list or dict."""

def log(message: str, /) -> None:
    """Write one line to the host log at info level."""
    ...

def api_root() -> str:
    """The path of the API root as a client reaches it: the path prefix of the server's base URL, then
    `/act`, for example `/restact/act`. The same in every call, whatever started it. Start a link with
    it, as in `api_root() + "/orders/17"`. Needs the `host-api-root` feature."""
    ...

def compose(verb: str, input: str = "") -> str:
    """Call another verb by path and name, such as "docs/a:summarize", and return its output text."""
    ...

def compose_limited(
    verb: str, input: str = "", fuel: Optional[int] = None, wall_ms: Optional[int] = None
) -> str:
    """`compose` with limits for this one call, over the called verb and everything it calls. Give at least one
    limit, above zero: `fuel` in the host's compute unit, `wall_ms` in milliseconds from the moment the called
    verb starts to run. A call that passes one raises, with `call-limit` in the message, and the script goes on.
    Needs the `composition-limits` feature."""
    ...

def publish(topic: str, name: str, data: str = "") -> None:
    """Publish an event on a topic, an object path.

    The verb needs the event grant, and the object's publish list (without one, the server's default) must admit it.
    """
    ...

def publish_ephemeral(topic: str, name: str, data: str = "") -> None:
    """`publish` for an event that only the streams open now with `?ephemeral=1` receive, and that is never stored:
    no id, no replay, no verb subscription.

    The checks and errors of `publish`; `data` may be at most 4096 bytes, with the `$publisher` member counted.
    Needs the `ephemeral-events` feature.
    """
    ...

class ObjShape:
    """The names of the properties, children and verbs of one object."""

    properties: list[str]
    """Names of the object's stored properties that the caller can read."""
    children: list[str]
    """Full paths of the object's direct children that the caller can read."""
    verbs: list[str]
    """Names of the verbs bound to the object."""

class BinaryValue(NamedTuple):
    """A binary value stored on an object."""

    content_type: str
    data: bytes

class QueryRow:
    """One object in a query page."""

    path: str
    """Full path of the object."""
    properties: dict[str, PropertyValue]
    """The properties the caller can read."""
    order_value: Optional[PropertyValue]
    """The value the page was ordered by. It is the path when `order_by` was not given, and None when the value is
    over `max_bytes`."""
    too_large: list[str]
    """Only with `max_bytes`: the names whose value is over it, in byte order."""

class ManyProperties:
    """What `obj.get_many_at` returns when it is given `max_bytes`."""

    properties: dict[str, PropertyValue]
    """The values within the limit."""
    too_large: list[str]
    """The names whose value is over the limit, in byte order."""

class QueryCursor:
    """Where the next page starts. Pass it back as `cursor=`."""

    order_value: str
    path: str

class QueryPage:
    """One page of objects the caller can read."""

    objects: list[QueryRow]
    cursor: Optional[QueryCursor]
    """None when there are no more pages."""

class Obj:
    """The data of the object the verb is bound to, and of other objects the caller can reach.

    The verb needs the object grant."""

    def get(self, name: str) -> Optional[PropertyValue]:
        """Read a property of the bound object. Returns None if it is absent or not readable."""
        ...

    def get_at(self, path: str, name: str) -> Optional[PropertyValue]:
        """Read a property of another object. Returns None if it is absent or not readable."""
        ...

    @overload
    def get_many_at(self, path: str, names: Union[list[str], tuple[str, ...]], *, max_bytes: int) -> ManyProperties:
        """The same with a limit for the bytes of each value (UTF-8 for a str, JSON text for anything else), so that a
        large value cannot use up the verb's compute budget. `max_bytes` is an int of at least 1; None is refused."""
        ...

    @overload
    def get_many_at(self, path: str, names: Union[list[str], tuple[str, ...]]) -> dict[str, PropertyValue]:
        """Read several properties of one object in one call: a dict with a key for each name `get_at` would give
        a value for. A name that is left out may be absent, hidden or reserved. More than 2048 names end the
        call with `invalid-input`, and values that are too large together end it with `memory-limit`, so ask for
        the names you need. Needs the `object-get-many` feature."""
        ...

    def get_bytes(self) -> Optional[BinaryValue]:
        """Read the bound object's binary value, or None when it has none. Raises if it is over the script read limit; read it from a compiled verb."""
        ...

    def get_bytes_at(self, path: str) -> Optional[BinaryValue]:
        """Read another object's binary value, or None when it has none or is not readable. Raises if it is over the script read limit."""
        ...

    def set(self, name: str, value: PropertyValue) -> None:
        """Write a property of the bound object. Raises invalid-input for None, which is not a value; use remove. Raises if the caller may not write it."""
        ...

    def remove(self, name: str) -> None:
        """Remove a property of the bound object. Removing an unset property succeeds. Raises if the caller may not remove it, and raises not-found when the bound object holds no data."""
        ...

    def remove_at(self, path: str, name: str) -> None:
        """Remove a property of another object. Raises not-found when no object is stored at `path`. Otherwise raises if the caller may not remove it; that error is not-found too when the caller may not read the object."""
        ...

    def remove_at_if(
        self,
        path: str,
        name: str,
        expected: Optional[PropertyValue] = None,
        compare: Optional[str] = None,
    ) -> None:
        """`remove_at` with a comparison: raises `precondition-failed` when the value differs. `expected` None
        or left out means "not set yet", and `compare` names the property it is compared with, by default
        `name`. Needs the `object-remove-if` feature."""
        ...

    def delete(self) -> None:
        """Delete the bound object, as a data-plane DELETE by the caller would. Actions only. Raises not-found when no object is stored or the caller may not read it, forbidden when the caller may not delete it, and object-binding when a verb is bound to it under strict binding."""
        ...

    def delete_at(self, path: str) -> None:
        """Delete another object by path, as `delete` does. Raises not-found when no object is stored at `path`."""
        ...

    def remove_bytes(self) -> None:
        """Remove the bound object's binary value; its properties stay. Succeeds when it has none. Raises not-found when no object is stored or the caller may not read it."""
        ...

    def remove_bytes_at(self, path: str) -> None:
        """Remove another object's binary value, as `remove_bytes` does."""
        ...

    def set_at(self, path: str, name: str, value: PropertyValue) -> None:
        """Write a property of another object. Raises if the caller may not write it."""
        ...

    def update_at(self, path: str, name: str, value: PropertyValue) -> None:
        """`set_at` that never creates: raises, with `not-found` in the message, when no object is stored at
        `path`. Needs the `object-update` feature."""
        ...

    def update_at_if(
        self,
        path: str,
        name: str,
        value: PropertyValue,
        expected: Optional[PropertyValue] = None,
        compare: Optional[str] = None,
    ) -> None:
        """`set_at_if` on a stored object only: raises `not-found` when there is none, `precondition-failed` when
        the value differs. `compare` names the property `expected` is compared with, by default `name`.
        Needs the `object-update` feature."""
        ...

    def set_subject(self, name: str) -> None:
        """Write the caller's real subject (not the value `subject()` returns) to a property of the bound object, without returning it."""
        ...

    def set_subject_at(self, path: str, name: str) -> None:
        """Write the caller's real subject (not the value `subject()` returns) to a property of another object, without returning it."""
        ...

    def set_at_if(self, path: str, name: str, value: PropertyValue, expected: Optional[PropertyValue] = None) -> None:
        """Write a property of an object only if it holds `expected` (None means it must be absent).

        Raises, with `precondition-failed` in the message, when it does not."""
        ...

    def path(self) -> Optional[str]:
        """The concrete path of the bound object, or None when the verb is not bound to one."""
        ...

    def query(
        self,
        prefix: Optional[str] = None,
        order_by: Optional[str] = None,
        descending: bool = False,
        predicate: Optional[dict[str, str]] = None,
        limit: Optional[int] = None,
        cursor: Optional[Union[QueryCursor, dict[str, str]]] = None,
        *,
        max_bytes: int = ...,
    ) -> QueryPage:
        """Read one page of the objects under a path prefix that the caller can read.

        A non-empty `prefix` must end in `/`; any other prefix, or one ending in `/` that no object path can begin with, fails the call with `invalid-input`. `predicate` is `{"key": name, "value": text}`. Pass the previous page's `cursor` (or a dict holding both of its members exactly as received) to continue. `max_bytes` leaves out each value of more bytes and lists its name in the row's `too_large` (the `object-get-many` feature); None is refused."""
        ...

    def query_select(
        self,
        prefix: Optional[str],
        properties: Union[list[str], tuple[str, ...]],
        order_by: Optional[str] = None,
        descending: bool = False,
        predicate: Optional[dict[str, str]] = None,
        limit: Optional[int] = None,
        cursor: Optional[Union[QueryCursor, dict[str, str]]] = None,
        *,
        max_bytes: int = ...,
    ) -> QueryPage:
        """`query`, returning only the named properties of each row, at most 1024 names; an empty list selects
        none. A name that is not set or not readable is left out. Needs the `verb-object-query-select` feature."""
        ...

    def shape(self) -> ObjShape:
        """List the property, child and verb names of the bound object."""
        ...

    def shape_at(self, path: str) -> ObjShape:
        """List the property, child and verb names of another object."""
        ...

class Caller:
    """Who is calling. It needs no grant."""

    def subject(self) -> Optional[str]:
        """The caller's id, or None when the caller is anonymous."""
        ...

    def is_anonymous(self) -> bool:
        """True when the caller has no credential."""
        ...

    def roles(self) -> list[str]:
        """The caller's roles."""
        ...

    def scopes(self) -> list[str]:
        """The caller's token scopes."""
        ...

    def groups(self) -> list[str]:
        """The caller's groups."""
        ...

    def actor(self) -> Optional[str]:
        """`"delegated"` under delegation when the host does not disclose real identifiers, the actor's id on one that does, or None when no delegation applies."""
        ...

    def subject_kind(self) -> str:
        """`"real"` or `"pairwise"`: the form of the subject and invoker this verb reads."""
        ...

    def invoker(self) -> Optional[str]:
        """The principal the whole call tree runs for, or None when nobody is signed in. Ends the verb with `forbidden` when it was deployed without the invoker grant or may not ask here."""
        ...

    def claim(self, name: str) -> Optional[str]:
        """One scalar claim from the caller's token, or None when it is not there."""
        ...

class LlmUsage:
    """The tokens one completion cost."""

    input_tokens: int
    output_tokens: int
    cache_read_tokens: int
    estimated_usd_micros: Optional[int]
    """A cost estimate in millionths of a dollar. None at meter tier 0, or when it does not fit 64 bits."""
    meter_tier: int
    """How the cost was measured: 0, 1 or 2."""

class LlmCompletion:
    """A model's answer."""

    text: str
    """The model's reply. Treat it as untrusted text."""
    dropped_content: bool
    """True when a non-text block of the provider's response was left out of `text`."""
    stop_reason: str
    model: str
    usage: LlmUsage

class LlmMessage(TypedDict):
    """One chat message. The host refuses any role other than "user" or "assistant"."""

    role: Literal["user", "assistant"]
    content: str

class LlmRequest(TypedDict):
    connector: str
    messages: list[LlmMessage]
    system: NotRequired[Optional[str]]
    model: NotRequired[Optional[str]]
    max_output_tokens: NotRequired[Optional[int]]
    temperature: NotRequired[Optional[float]]

class Llm:
    """The model capability. The verb needs the llm grant, and it cannot be a function."""

    def complete(self, request: LlmRequest, /) -> LlmCompletion:
        """Ask a model for one text completion through a connector.

        The dict has `connector` and `messages` (a non-empty list of `{"role", "content"}` dicts),
        and optionally `system`, `model`, `max_output_tokens` and `temperature`. A role other than
        "user" or "assistant" is refused. Raises if the call is refused."""
        ...

class Request:
    """The request that started this run (ADR-0161)."""

    def method(self) -> str:
        """The HTTP method. A call that did not come from an HTTP request reports a synthetic one.
        In a verb not deployed with `http=true`, the call ends the invocation as a 500 `trap`."""
        ...

    def header(self, name: str) -> Optional[str]:
        """A request header the verb declared in `request_headers`, matched case-insensitively, or None
        when the request lacks it. An undeclared name raises. In a verb not deployed with
        `http=true`, any call of `request` or `response`, `method()` included, ends the invocation as a 500 `trap`."""
        ...

    def query(self, name: str) -> Optional[str]:
        """The first value of a query parameter the verb declared in `request_query`, or None when the
        request lacks it. An undeclared name raises."""
        ...

    def query_all(self, name: str) -> list[str]:
        """Every value of a query parameter the verb declared in `request_query`, in the order sent; an
        empty list when the request lacks it. An undeclared name raises."""
        ...

class Response:
    """The verb's own HTTP response. Only a verb deployed with `http=true` may use it (any call otherwise ends the invocation as a 500 `trap`); the host
    refuses a status, header or content type the verb may not answer, and a refusal is final."""

    def set_status(self, status: int) -> None:
        """Set the response status."""
        ...

    def set_header(self, name: str, value: str) -> None:
        """Set a response header field from the allowed set."""
        ...

    def set_content_type(self, value: str) -> None:
        """Set the response content type, which must be one the verb declared."""
        ...

obj: Obj
llm: Llm
caller: Caller
request: Request
response: Response
