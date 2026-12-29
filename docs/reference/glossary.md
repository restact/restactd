# Glossary

**Accessor verb.** A verb named `get`, `list`, `create`, `update`, `set` or `delete` on an object. A matching request for that object's data runs the verb instead of reading or writing the store directly. See [Verbs, objects and routes](../concepts/verbs-and-objects.md#accessor-verbs).

**Action.** A verb called with `POST` that may change state. Compare *function*.

**Attenuation.** The rule that a callee gets at most the authority of its caller. A composed verb or a gated capability call never gains authority on the way down, except a verb deployed to run as its owner. See [Identity and authority](../concepts/identity-and-authority.md).

**Binding mode.** The server setting that decides what happens when you deploy a verb on an object that does not exist: `implicit` allows it and leaves object and verb independent, and `strict` refuses with `409`. Set with `RESTACT_OBJECT_BINDING`; the default is `strict` when authentication is configured and `implicit` otherwise.

**Capability.** A host interface a verb may import, such as `object`, `compose`, `event` or `llm`. A verb can call only the capabilities it imports and the host grants. See [Capabilities and budgets](../concepts/capabilities-and-budgets.md).

**Coupled mode.** The binding mode `strict`. In it an object and its verbs belong together: you must own an existing object, and be allowed to write it, to deploy a verb onto it, and deleting the object deletes its bound verbs, except that the delete is refused while one of them runs as its owner or has the invoker grant, or, with objects stored below it, has a data property that is `shared` or not readable by `public`.

**Epoch.** The Wasmtime mechanism restactd uses for the wall-clock limit. The host advances a counter on a timer, and a verb that is still running when it passes the deadline stops with `504`.

**Feature token.** A string in `service.features` of the discovery document that says an optional behaviour is present. See [Feature flags in discovery](features.md).

**Fuel.** Wasmtime's deterministic count of executed instructions, used as the CPU limit. A verb that spends it all stops with `429`.

**Function.** A verb called with `GET`. It cannot write, publish or call an action, so its result is safe to cache. Compare *action*.

**Lifecycle hook.** A hook name is `on` plus an uppercase letter (`onCreate`, `onFoo`); it deploys only as an action. The server fires three of them, `onCreate`, `onChange` and `onDelete`, after a write or delete to the object commits, and each runs as its registrant. See [Lifecycle hooks](../guides/lifecycle-hooks.md).

**Object.** A path in the server's tree. It holds data and may have verbs bound to it.

**Presentation verbs.** An optional extension of REST:ACT in which a function returns a declarative UI document (media type `application/vnd.restact.ui+json`) instead of data. Specified in a separate draft in the [Specification repository](https://github.com/restact/restact).

**Registrant.** The principal who deployed a lifecycle hook or registered a schedule or subscription. These later run with the registrant's authority and nothing more.

**Run as the caller.** The default identity of a verb: it executes with the authority of whoever called it, not its owner's or the server's. A verb can opt into running as its owner, but the caller must still be allowed to execute it. See [Identity and authority](../concepts/identity-and-authority.md).

**Runner.** The shared component that interprets script verbs: QuickJS for JavaScript and monty for Python. See [Language tiers](../concepts/language-tiers.md).

**Verb.** A sandboxed program, uploaded over HTTP or registered by the embedding program as a native verb, and called at `/act/<object>:<verb>`. It is either a *function* or an *action*.
