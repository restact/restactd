// library:addBookView — a PRESENTATION verb (ADR-0056) bound to the `library` object that
// returns a `form` UI document. The form's submit targets the `library:addBook` ACTION verb,
// so even the "add a book" affordance is server-authored UI: the generic client renders the
// form and posts the field values. Deployed kind=function,
// produces=application/vnd.restact.ui+json.
function invoke(input) {
  return {
    type: "form",
    title: "Add a book",
    fields: [
      { name: "title", label: "Title", placeholder: "The Left Hand of Darkness" },
      { name: "author", label: "Author", placeholder: "Ursula K. Le Guin" },
      { name: "series", label: "Series", placeholder: "Hainish Cycle" },
      { name: "year", label: "Year", placeholder: "1969" },
      { name: "pages", label: "Pages", placeholder: "304" }
    ],
    submit: { label: "Add book", verb: "library:addBook", method: "POST" }
  };
}
