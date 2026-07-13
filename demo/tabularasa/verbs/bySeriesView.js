// library:bySeriesView — a PRESENTATION verb (ADR-0056) deployed LIVE by tabularasa-demo.sh
// to prove the payoff: an agent adds an entirely new view (a table grouped by series) with a
// single POST /v1/modules, and the tabularasa client shows a new "By Series" nav tab on the
// next load — with zero client changes. Bound to the `library` object; deployed kind=function,
// produces=application/vnd.restact.ui+json.
function invoke(input) {
  var raw = obj.get("books");
  var books = [];
  if (raw) { try { books = JSON.parse(raw); } catch (e) { books = []; } }
  books.sort(function (a, b) {
    var s = String(a.series || "~").localeCompare(String(b.series || "~"));
    return s !== 0 ? s : String(a.title || "").localeCompare(String(b.title || ""));
  });
  var rows = books.map(function (b) {
    return [b.series || "—", b.title || "", b.author || "", b.year || ""];
  });
  return {
    type: "page",
    title: "By Series",
    blocks: [
      { type: "text", style: "muted", value: "Grouped by series — rendered by the library:bySeriesView verb, deployed live with no client change." },
      { type: "table", columns: ["Series", "Title", "Author", "Year"], rows: rows }
    ]
  };
}
