// library/book/{id}:detailView — a config-driven PRESENTATION verb (ADR-0056). Bound to each
// book, it renders the book's fields and reads the LIBRARY's config flags via `getAt` to
// decide what else to show, so the demo can toggle features live by changing data:
//   library.showPages  == "true"  -> add a Pages row
//   library.capRatings == "true"  -> add a Rating row + a row of Rate actions (the ratings
//                                    capability; the actions invoke this book's :rate verb)
// The book stores its own `id`, so the verb can build its own action routes.
// kind=function, produces=application/vnd.restact.ui+json.
function invoke(input) {
  var id = obj.get("id") || "";
  function field(label, name) { return { type: "field", label: label, value: obj.get(name) || "—" }; }
  var fields = [field("Title", "title"), field("Author", "author"), field("Series", "series"), field("Year", "year")];
  if (obj.getAt("library", "showPages") === "true") fields.push(field("Pages", "pages"));

  var ratingsOn = obj.getAt("library", "capRatings") === "true";
  if (ratingsOn) {
    var r = obj.get("rating");
    fields.push({ type: "field", label: "Rating", value: r ? ("★ " + r + " / 5") : "unrated" });
  }

  var blocks = [{ type: "fieldList", fields: fields }];
  if (ratingsOn && id) {
    var buttons = [];
    for (var n = 1; n <= 5; n++) {
      buttons.push({ type: "action", label: "Rate " + n, verb: "library/book/" + id + ":rate",
                     method: "POST", input: { rating: String(n) } });
    }
    blocks.push({ type: "card", title: "Rate this book", actions: buttons });
  }
  blocks.push({ type: "link", label: "← Back to the library", view: "library:homeView" });
  return { type: "page", title: obj.get("title") || "Book", blocks: blocks };
}
