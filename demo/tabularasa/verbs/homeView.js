// library:homeView — a config-driven PRESENTATION verb (ADR-0056). Bound to `library`, it
// reads the denormalized `books` index and returns a grid of book cards. It shows a banner
// only when the owner has set `library.homeBanner`, and stamps a ★ rating badge when the
// ratings capability has populated one — so tabularasa-demo.sh can toggle those live by
// changing DATA, with no redeploy. kind=function, produces=application/vnd.restact.ui+json.
function invoke(input) {
  var raw = obj.get("books");
  var books = [];
  if (raw) { try { books = JSON.parse(raw); } catch (e) { books = []; } }
  var cards = books.map(function (b) {
    var badges = [];
    if (b.series) badges.push(b.series);
    if (b.year) badges.push(b.year);
    if (b.rating) badges.push("★ " + b.rating);
    return {
      type: "card",
      title: b.title || "(untitled)",
      subtitle: b.author ? "by " + b.author : "",
      badges: badges,
      link: { view: "library/book/" + b.id + ":detailView" }
    };
  });
  var blocks = [];
  var banner = obj.get("homeBanner");
  if (banner) blocks.push({ type: "callout", style: "info", title: "The shelf", value: banner });
  blocks.push({ type: "grid", items: cards });
  return { type: "page", title: obj.get("title") || "Library", blocks: blocks };
}
