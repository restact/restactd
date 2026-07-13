// library:dashboardView — a config-driven dashboard PRESENTATION verb (ADR-0056). Bound to
// `library`; always shows a hero + stat tiles + a "titles by series" chart, and adds sections
// when the owner enables them via config flags, so the demo can add/remove dashboard pieces
// live by changing data:
//   library.dashDecades == "true"  -> also chart titles by decade (as a second column)
//   library.capRatings  == "true"  -> add a "Top rated" chart (the ratings capability)
//   library.dashAuthors == "true"  -> add a by-author table
// kind=function, produces=application/vnd.restact.ui+json.
function invoke(input) {
  var raw = obj.get("books");
  var books = [];
  if (raw) { try { books = JSON.parse(raw); } catch (e) { books = []; } }

  var authors = {}, series = {}, decades = {};
  var minY = null, maxY = null;
  books.forEach(function (b) {
    if (b.author) {
      authors[b.author] = authors[b.author] || { count: 0, series: {} };
      authors[b.author].count++;
      if (b.series) authors[b.author].series[b.series] = true;
    }
    if (b.series) series[b.series] = (series[b.series] || 0) + 1;
    var y = parseInt(b.year, 10);
    if (!isNaN(y)) {
      if (minY === null || y < minY) minY = y;
      if (maxY === null || y > maxY) maxY = y;
      var d = (Math.floor(y / 10) * 10) + "s";
      decades[d] = (decades[d] || 0) + 1;
    }
  });
  function bars(map, byKey) {
    var keys = Object.keys(map);
    keys.sort(byKey ? function (a, b) { return a < b ? -1 : a > b ? 1 : 0; }
                    : function (a, b) { return map[b] - map[a]; });
    return keys.map(function (k) { return { label: k, value: map[k] }; });
  }

  var nAuthors = Object.keys(authors).length, nSeries = Object.keys(series).length;
  var span = (minY !== null && maxY !== null) ? (minY + "–" + maxY) : "—";
  var seriesChart = { type: "barChart", title: "Titles by series", bars: bars(series, false) };

  var blocks = [
    { type: "callout", style: "hero",
      value: books.length + " titles across " + nSeries + " series, spanning " + span + "." },
    { type: "grid", items: [
      { type: "stat", label: "Titles", value: String(books.length) },
      { type: "stat", label: "Authors", value: String(nAuthors) },
      { type: "stat", label: "Series", value: String(nSeries) },
      { type: "stat", label: "Years", value: span, hint: (maxY && minY) ? (maxY - minY) + " year span" : "" }
    ] },
    { type: "divider", label: "Collection shape" }
  ];

  if (obj.get("dashDecades") === "true") {
    blocks.push({ type: "columns", of: [
      [seriesChart],
      [{ type: "barChart", title: "Titles by decade", bars: bars(decades, true) }]
    ] });
  } else {
    blocks.push(seriesChart);
  }

  if (obj.get("capRatings") === "true") {
    var rated = books.filter(function (b) { return b.rating; })
      .sort(function (a, b) { return Number(b.rating) - Number(a.rating); })
      .slice(0, 6)
      .map(function (b) { return { label: b.title, value: Number(b.rating) }; });
    blocks.push({ type: "divider", label: "Top rated" });
    blocks.push({ type: "barChart", title: "Highest rated", unit: "★", bars: rated });
  }

  if (obj.get("dashAuthors") === "true") {
    var rows = Object.keys(authors)
      .sort(function (a, b) { return authors[b].count - authors[a].count; })
      .map(function (name) {
        return [name, String(authors[name].count), String(Object.keys(authors[name].series).length)];
      });
    blocks.push({ type: "divider", label: "By author" });
    blocks.push({ type: "table", columns: ["Author", "Titles", "Series"], rows: rows });
  }

  return { type: "page", title: "Library dashboard", blocks: blocks };
}
