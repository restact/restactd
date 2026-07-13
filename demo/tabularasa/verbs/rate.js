// library/book/{id}:rate — an ACTION verb (a NEW capability added live by the ratings demo).
// Bound to each book; it sets the book's `rating` (clamped 1–5) on the book object AND updates
// the denormalized `library.books` index (so the home badges + dashboard "Top rated" reflect
// it). Runs as the caller. kind=action, produces=application/json.
function invoke(input) {
  var d = {};
  try { d = JSON.parse(input || "{}"); } catch (e) { d = {}; }
  var r = parseInt(d.rating, 10);
  if (isNaN(r) || r < 1) r = 1;
  if (r > 5) r = 5;

  obj.set("rating", String(r));

  var id = obj.get("id") || "";
  var raw = obj.getAt("library", "books");
  var arr = [];
  if (raw) { try { arr = JSON.parse(raw); } catch (e) { arr = []; } }
  for (var i = 0; i < arr.length; i++) { if (arr[i].id === id) { arr[i].rating = String(r); } }
  obj.setAt("library", "books", JSON.stringify(arr));

  return { ok: true, id: id, rating: r };
}
