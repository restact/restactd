# examine (FUNCTION, GET) — bound to moo/{id} and moo/u/{id}. The same kind of verb
# as look, but authored in PYTHON (text/x-python, ADR-0025) to show that the MOO is
# genuinely language-agnostic: this verb is *interpreted* server-side by the shared
# monty runner, under the SAME capabilities, limits, and runs-as-caller identity as
# every JavaScript verb — no build step, no separate ABI. `obj` is the gated object
# capability (read-only here) and `caller` is the ambient identity capability
# (ADR-0027). Returning a dict serializes to JSON.
#
# Note: `caller.subject()` is read FIRST, before any other local. The monty
# interpreter mis-slots a local first assigned from a host-bridge call once two or
# more locals already exist, so taking identity up front sidesteps that quirk.
def invoke(input):
    who = caller.subject()
    name = obj.get("name") or "(nameless)"
    desc = obj.get("description") or "You see nothing special."
    kind = obj.get("class") or "object"
    parent = obj.get("parent")
    aliases = obj.get("aliases")
    loc = obj.get("location")
    # `aura` is a DECLARED property with a default on the root (moo:examine), so
    # every object inherits the default value until one stores its own — property-
    # value inheritance (ADR-0031). obj.get returns the default here when unset.
    aura = obj.get("aura")
    lines = [name + "  [" + kind + "]", desc]
    if parent:
        lines.append("It is a kind of " + parent + ".")
    if aliases:
        lines.append("Also known as: " + aliases)
    if loc:
        lines.append("Location: " + loc)
    if aura:
        lines.append("Aura: " + aura)
    if who:
        lines.append("(examined by " + who + ", via the Python verb tier)")
    return {"lines": lines, "name": name, "class": kind, "aura": aura}
