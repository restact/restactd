// hello — a FUNCTION (invoked with GET): pure, no side effects, cacheable.
// Returns a greeting for the request body (or "world" if it's empty).
import { input, reply } from "./act";

export function act_invoke(): void {
  const who = input();
  reply("Hello, " + (who.length > 0 ? who : "world") + "!");
}
