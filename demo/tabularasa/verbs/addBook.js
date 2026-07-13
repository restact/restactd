// library:addBook — an ACTION verb (the functional-mutation half). Bound to the `library`
// object. It creates a new `library/book/<id>` object (a real REST/ACT noun, for drill-down)
// AND appends the record to the denormalized `library.books` index the collection views read.
// Deployed kind=action, produces=application/json. Runs as the caller, so its writes are
// authorized as the caller.
function invoke(input) {
  var d = {};
  try { d = JSON.parse(input || "{}"); } catch (e) { d = {}; }
  var title = (d.title || "").toString().trim();
  if (!title) throw new Error("title is required");

  var raw = obj.get("books");
  var arr = [];
  if (raw) { try { arr = JSON.parse(raw); } catch (e) { arr = []; } }

  function slug(s) {
    return String(s).toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40);
  }
  var taken = {};
  arr.forEach(function (b) { taken[b.id] = true; });
  var base = slug(title) || "book";
  var id = base, n = 2;
  while (taken[id]) { id = base + "-" + n; n++; }

  var rec = {
    id: id,
    title: title,
    author: (d.author || "").toString(),
    series: (d.series || "").toString(),
    year: (d.year || "").toString(),
    pages: (d.pages || "").toString()
  };

  // Write the child object property-by-property (setAt writes one property at a time). The
  // `id` is stored too so config-driven verbs (detailView, rate) can build their own routes.
  obj.setAt("library/book/" + id, "id", id);
  obj.setAt("library/book/" + id, "title", rec.title);
  obj.setAt("library/book/" + id, "author", rec.author);
  obj.setAt("library/book/" + id, "series", rec.series);
  obj.setAt("library/book/" + id, "year", rec.year);
  obj.setAt("library/book/" + id, "pages", rec.pages);

  arr.push(rec);
  obj.set("books", JSON.stringify(arr));

  return { ok: true, id: id };
}
