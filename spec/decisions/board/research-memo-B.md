# Research memo B: prior art for ADR-0118

Researcher (non-voting), 2026-10-17. This memo answers Section B of `research-questions.md` (B1 to
B6). It takes no position on any motion.

**Evidence labels used below**

- **tested**: I ran it. The harnesses are in the session scratchpad at
  `/tmp/claude-1000/-home-chris-code-restact/996e25d7-ed0c-4562-8a1d-469065097941/scratchpad/b1/`,
  and each row names the version run.
- **source**: I read the project's source code but did not run it.
- **spec / docs**: a primary specification or the vendor's own documentation, quoted.
- **inference**: no source found. Used sparingly, and labeled each time.

For most systems in B2, B3 and B6, the only sources are the vendor's documentation of its own
product. That is primary for how the product behaves, but nobody independent has verified it. I
checked independently only where a row says tested. Every docs page was read on 2026-10-17, and the
"updated" date is the one the page itself showed.

---

## B1. Route precedence for same-length overlapping patterns

> Same-length overlapping route patterns: which rule do these apply? OpenAPI 3.1 path matching;
> JAX-RS (JSR 370 §3.7.2); Spring `PathPattern`; matchit/axum; Go httprouter, and Go 1.22
> `ServeMux`; Express `path-to-regexp`; Rails; ASP.NET Core; Envoy. The candidate rules are
> left-to-right static-before-parameter, a count of literals, or refusing the overlap at deploy.

**Test shape.** I used a "crossed pair": `/a/1/{x}` and `/a/{y}/b`, with the request `/a/1/b`. Both
patterns have the same length and two literal segments each, and both match. This is the
restact#370 shape. I also tried `/ws/1/{id}` against `/ws/{id}/p`, with the same results.

| System | Version | Evidence | Rule class | Crossed pair on `/a/1/b` | When the overlap surfaces |
|---|---|---|---|---|---|
| OpenAPI | 3.1.0, 3.1.1, 3.2.0 | spec | none for crossed pairs ("up to the tooling") | unspecified | never: left to tooling |
| JAX-RS (Jakarta REST) | 3.1 spec §3.7.2 | spec, not executed | count of literal **characters**, then count of capture groups | tie | classes: no tie rule stated. Methods: "SHOULD report a warning" |
| Spring `PathPattern` and MVC | 6.2.19 jars; `main` source | tested (comparator); source (MVC) | fewer captures and wildcards, then longer literal length | comparator returns 0. A sort falls back to pattern-string order. MVC throws at request time | request time. Registration catches only identical mappings |
| matchit / axum | matchit 0.7.3, 0.8.4, 0.9.2; axum 0.8.9 docs | tested and docs | left to right, static before parameter, with backtracking | `/a/1/{x}`, in either insert order | insert error only for the same shape with different parameter names |
| Go `net/http.ServeMux` | go1.27 toolchain, `go.mod` 1.22 | tested and docs | refuse at registration unless one pattern's match set is a strict subset of the other's | **panic at registration**, either order | registration |
| julienschmidt/httprouter | v1.3.0, master 2024-01-30 | tested and docs | refuse any static/parameter mix at a segment | panic at registration, either order | registration |
| Express (`path-to-regexp`) | 4.22.3 (p2r 0.1.13), 5.3.0 (p2r 8.4.2) | tested and docs | registration order | the first registered route | never |
| Rails | actionpack 8.1.4 | tested and docs | definition order | the first defined route | never |
| ASP.NET Core | SDK 9.0.319; aspnetcore `main` source | tested and source | left to right, one precedence digit per segment | `/a/1/{x}`, in either registration order | request time (`AmbiguousMatchException`), only on a full precedence and order tie |
| Envoy | docs for 1.41.0-dev | docs | configuration order | the first route listed | never |

### Evidence per system

**OpenAPI (spec).**
- OAS 3.1.1 §4.8.8.1 (3.2.0 §4.8.1, the same text in 3.1.0) says:
  > "When matching URLs, concrete (non-templated) paths would be matched before their templated
  > counterparts. Templated paths with the same hierarchy but different templated names MUST NOT
  > exist as they are identical. In case of ambiguous matching, it's up to the tooling to decide
  > which one to use."

  Sources: https://spec.openapis.org/oas/v3.1.1.html and https://spec.openapis.org/oas/v3.2.0.html
  (3.2.0 published 2025-09-19).
- The worked example in §4.8.8.2 (3.2.0 §4.8.2.1) lists `/{entity}/me` and `/books/{id}` as paths
  that "may lead to ambiguous resolution". That is the crossed shape, and OpenAPI gives no rule
  for it.

**JAX-RS / Jakarta REST 3.1 §3.7.2 (spec, not executed).**
- Source: https://jakarta.ee/specifications/restful-ws/3.1/jakarta-restful-ws-spec-3.1.html. I did
  not fetch JSR 370 (JAX-RS 2.1) itself. I believe the algorithm is unchanged, but that is an
  inference.
- Candidates are sorted "using the number of literal characters[6] in each member as the primary
  key (descending), the number of capturing groups as a secondary key (descending)", with
  non-default regular expressions as the tertiary key.
- Footnote 6: "literal characters means those not resulting from template variable substitution."
- The step then says "Set R_match to be the first member of E" and gives no tie rule.
- For method selection it says "implementations SHOULD report a warning and select one … in an
  implementation dependent manner."
- The key counts characters, not segments, and ignores position. The crossed pair ties (the same
  literal-character count). A longer literal also outranks an earlier one: `/a/{y}/bb` beats
  `/a/1/{x}`.

**Spring (tested with the 6.2.19 jars in `eclipse-temurin:21-jdk`; source on `main`).**
- `PathPattern.SPECIFICITY_COMPARATOR` (`spring-web/.../util/pattern/PathPattern.java:97`, `main`)
  ranks catch-all patterns last. It then compares a score of captures + 100 × wildcards (lower
  wins), then the normalized length (longer wins; each capture counts as one character).
- For the crossed pair the comparator returns 0 (tested).
- `PathPattern.compareTo` (`:360`) then falls back to comparing the pattern strings. That returned
  −74, so `/a/1/{x}` sorts first, but only by string order.
- Spring MVC ranks with `SPECIFICITY_COMPARATOR`: `PathPatternsRequestCondition.compareTo` at
  `:221-239` and `RequestMappingInfo.compareTo` at `:476+` (`spring-webmvc`, `main`).
- On a full tie, `AbstractHandlerMethodMapping` `:417-424` throws
  `IllegalStateException("Ambiguous handler methods mapped for '…'")` **at request time**.
- At registration, `validateMethodMapping` (`:637-645`) rejects only identical mappings.
- Also tested: `/a/1/{x}` against `/a/{y}/bb` gives `/a/{y}/bb`. Literal length wins, not
  position.

**matchit and axum (tested).**
- I tested matchit 0.7.3 with its `:param` syntax, and 0.8.4 and 0.9.2 with `{param}`.
- The static segment wins at the first segment where the patterns differ, whatever the insert
  order, and the router backtracks. With `/a/1/q` and `/a/{y}/b` registered, `/a/1/b` reaches
  `/a/{y}/b`.
- The same structure with a different parameter name is an insert error: "Insertion failed due to
  conflict with previously registered route".
- README (https://github.com/ibraheemdev/matchit): "Static and dynamic route segments are allowed
  to overlap. If they do, static segments will be given higher priority".
- axum 0.8.9 `Router::route` (https://docs.rs/axum/latest/axum/routing/struct.Router.html):
  "Panics if the route overlaps with another route", and "The static route `/foo` and the dynamic
  route `/{key}` are not considered to overlap and `/foo` will take precedence."

**Go `ServeMux` (tested).**
- Registering the second pattern of the crossed pair panics in either order: "…conflicts with
  pattern … both match some paths, like "/a/1/b". But neither is more specific than the other."
- Docs (https://pkg.go.dev/net/http#hdr-Precedence): a pattern is more specific if it matches a
  strict subset of the other's requests. "If neither is more specific, then the patterns
  conflict… If a pattern passed to ServeMux.Handle or ServeMux.HandleFunc conflicts with another
  pattern that is already registered, those functions panic."
- A static and a parameter at the same position, where one pattern is a subset of the other
  (`/a/{y}` and `/a/1`), is accepted, and `/a/1` wins.
- Design rationale: proposal golang/go#61410 (opened 2023-07-18, accepted), "Using specificity for
  matching is easy to describe and preserves the order-independence…". The panic message includes
  an example path.

**httprouter (tested, v1.3.0 and master 2024-01-30).**
- It panics on any static/parameter overlap at a segment, including the crossed pair. The messages
  are "wildcard route ':y' conflicts with existing children…" and "'1' in new path '/a/1/:x'
  conflicts with existing wildcard ':y'…".
- README: "a request can only match exactly one or no route", and "you can not register static
  routes and parameters for the same path segment."

**Express (tested, 4.22.3 and 5.3.0).**
- The first registered route wins, even a parameter route over a static one.
- Docs (https://expressjs.com/en/guide/writing-middleware.html): "The order of middleware loading
  is important: middleware functions that are loaded first are also executed first."

**Rails (tested, actionpack 8.1.4).**
- The first defined route wins.
- Guide (https://guides.rubyonrails.org/routing.html): "Rails routes are matched in the order they
  are specified."

**ASP.NET Core (tested on SDK 9.0.319; source `RoutePrecedence.cs`, `aspnetcore` `main`).**
- `RoutePrecedence.ComputeInbound` (`src/Http/Routing/src/Template/RoutePrecedence.cs:35-47`)
  gives each segment one decimal digit, with the leftmost segment most significant. The digits are
  literal 1, multipart or constrained parameter 2, parameter 3, constrained catch-all 4,
  catch-all 5.
- That makes `/a/1/{x}` = 1.13 and `/a/{y}/b` = 1.31, so the lower value, `/a/1/{x}`, wins. The
  harness got that result in both registration orders (`dotnet/out.log`: `order A /a/1/b ->
  /a/1/{x}`, `order B /a/1/b -> /a/1/{x}`).
- A full tie in order and precedence raises `AmbiguousMatchException` at match time
  (`DefaultEndpointSelector.cs:124`).
- The docs say "it isn't possible … to compute ahead of time the ambiguous routes", and list
  "Templates with more segments are considered more specific. A segment with literal text is
  considered more specific than a parameter segment…"
  (https://learn.microsoft.com/en-us/aspnet/core/fundamentals/routing, ms.date 2026-09-18).

**Envoy (docs).**
- `VirtualHost.routes`
  (https://www.envoyproxy.io/docs/envoy/latest/api-v3/config/route/v3/route_components.proto):
  "The list of routes that will be matched, in order… The first route that matches will be used."

### Tally against the three candidate rules

- **Left to right, static before parameter:** matchit/axum, ASP.NET Core. ADR-0118 D8 describes
  this rule.
- **Counting:** JAX-RS (literal characters, not segments) and Spring (captures, then literal
  length). Both tie on the crossed pair. Spring raises an error at request time. JAX-RS states no
  tie rule.
- **Refuse at registration:** Go `ServeMux` refuses only pairs where neither is more specific,
  which is exactly the crossed pair. httprouter is stricter and refuses any static/parameter mix.
- **Registration or configuration order:** Express, Rails, Envoy. This rule depends on order,
  which restact's registry cannot use (see adjacent fact 1).
- **Left to tooling:** OpenAPI.

No sampled system uses "count of literal segments" as restact does today. The closest are JAX-RS
(characters) and Spring (captures and length), and both leave the crossed pair as a tie.

---

## B2. Creating a parent above other principals' children; anti-squatting

> Creating a parent above existing children owned by others, and anti-squatting in hierarchical
> namespaces. How do these handle it, and with what status code or error vocabulary? GCS
> HNS/managed folders; ADLS Gen2; S3 directory buckets; WebDAV (RFC 4918 §9.7.1, RFC 3744 ACL);
> POSIX; Firestore rules; Zanzibar/SpiceDB; Kubernetes HNC; npm scopes; DNS delegation. Is "the
> parent must exist, plus parent-granted creation" the dominant end state?

| System | Must the parent exist? | Who may create a child | Can a parent be made above existing children owned by others? | Refusal vocabulary |
|---|---|---|---|---|
| POSIX | yes | write + search on the parent | no: a non-empty directory cannot be removed, so this state is unreachable | `ENOENT`, `EACCES`, `ENOTEMPTY`/`EEXIST` |
| ADLS Gen2 (HNS) | yes, in the ACL model | `-WX` on the parent, `--X` on ancestors | not by ACL. Implicit parent creation on upload: **not established** | `409 PathAlreadyExists`/`PathConflict`/`DirectoryNotEmpty`, `404 RenameDestinationParentPathNotFound` |
| WebDAV | yes, MUST | `DAV:bind` on the parent collection (RFC 3744) | no: collection DELETE is Depth infinity | `409` (missing parent), `403` + `DAV:need-privileges` |
| S3 directory buckets | no, parents are auto-created | IAM / bucket policy; no per-object owner | moot: no per-object ownership (ACLs disabled) | n/a |
| S3 general purpose | no, flat keyspace | IAM / bucket policy | a "folder" is a 0-byte `X/` object and carries no authority | n/a |
| GCS HNS | no, parents auto-created | IAM; HNS requires uniform bucket-level access | moot: no object ACLs | n/a |
| GCS managed folders | n/a (a prefix) | creating one needs bucket-level `roles/storage.folderAdmin` | **yes**, and its IAM then covers pre-existing objects under the prefix. Only a bucket-level admin can do it | IAM denial |
| Firestore | no: documents exist under nonexistent ancestors | whatever the rules say | **yes**, with no built-in guard. Rules do not cascade | rules denial |
| Zanzibar / SpiceDB | no object lifecycle | the application writes the tuples | application policy | n/a |
| Kubernetes HNC (archived) | yes | an anchor in the parent; reparenting needs admin on **both** sides | no adoption: an anchor over an existing namespace goes to `Conflict` | condition codes (`Conflict`, `SubnamespaceAnchorMissing`) |
| npm scopes | the scope is allocated with the account | only the scope owner or org members | unreachable: no unowned scope exists | (squatting is a Terms of Use matter) |
| DNS | yes: the parent zone delegates | the parent zone's owners agree to delegate | the parent always has authority over its subtree | administrative |
| GCP folders / projects | yes | Folder Admin/Creator at the parent; a move needs `move` on source **and** destination | a folder must be empty to delete | IAM denial |
| ZooKeeper | yes | `CREATE` on the parent; ACLs not recursive | no: a parent cannot be deleted while it has children | `NoNode`, `NotEmpty` |

### Evidence

**POSIX (spec).** IEEE Std 1003.1-2024 (Issue 8).
- `mkdir()` ENOENT: "A component of the path prefix of *path* does not name an existing file…"
- `mkdir()` EACCES: "Search permission is denied on a component of the path prefix, or write
  permission is denied on the parent directory of the directory to be created."
  (https://pubs.opengroup.org/onlinepubs/9799919799/functions/mkdir.html)
- `open()` EACCES: "…or the file does not exist and write permission is denied for the parent
  directory of the file to be created".
  (https://pubs.opengroup.org/onlinepubs/9799919799/functions/open.html)
- `rmdir()` EEXIST or ENOTEMPTY: "The path argument names a directory that is not an empty
  directory…" (https://pubs.opengroup.org/onlinepubs/9799919799/functions/rmdir.html)

**ADLS Gen2 (vendor docs, ms.date 2026-07-02).**
- Source: https://learn.microsoft.com/en-us/azure/storage/blobs/data-lake-storage-access-control
- Creating a file needs `-WX` on the parent and `--X` on each ancestor.
- "The user who creates the item is automatically the owning user", and "Only super-users can
  change the owning user".
- Sticky bit: "only the child item's owning user, the directory's owner, or the superuser can
  delete or rename a child item."
- Default ACLs apply only to children created afterwards.
- Path Create errors
  (https://learn.microsoft.com/en-us/rest/api/storageservices/datalakestoragegen2/path/create)
  include `409 PathAlreadyExists`, `PathConflict` and `DirectoryNotEmpty`, and
  `404 RenameDestinationParentPathNotFound`.
- I could not establish from primary docs whether an upload creates missing parent directories
  implicitly, or what owner such a directory would get.

**WebDAV (spec).**
- RFC 4918 §9.7.1: "A PUT that would result in the creation of a resource without an appropriately
  scoped parent collection MUST fail with a 409 (Conflict)."
- §9.3.1 (MKCOL): 409 "until one or more intermediate collections have been created. The server
  MUST NOT create those intermediate collections automatically". It gives 403 when "the server
  does not allow the creation of collections at the given location… or the parent collection…
  cannot accept members", and 405 when the URL is already mapped.
- §9.6.1: "The DELETE method on a collection MUST act as if a "Depth: infinity" header was used
  on it."
- RFC 3744 §3.9: "The DAV:bind privilege allows a method to add a new member URL to the specified
  collection (for example via PUT or MKCOL)". §3.10 covers unbind.
- RFC 3744 §7.1.1: insufficient privilege gives 403 with `DAV:need-privileges`, naming the resource
  and the privilege.

**S3 (vendor docs).**
- Directory buckets
  (https://docs.aws.amazon.com/AmazonS3/latest/userguide/directory-buckets-overview.html): "the
  object key `dir1/dir2/file1.txt` results in the directories `dir1/` and `dir2/` being
  automatically created". Also: "S3 Object Ownership is set to bucket owner enforced and access
  control lists (ACLs) are disabled".
- General purpose buckets
  (https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-folders.html): "Amazon S3 general
  purpose buckets have a flat structure instead of a hierarchy". A console folder is "a 0-byte
  object. This object key is set to the folder name that you provided plus a trailing forward
  slash".

**GCS (vendor docs, updated 2026-10-13).**
- HNS (https://docs.cloud.google.com/storage/docs/hns-overview): "Operations like Upload, Rewrite,
  and Compose automatically create any missing parent folders". HNS requires uniform bucket-level
  access, so there are no object ACLs.
- Managed folders (https://docs.cloud.google.com/storage/docs/managed-folders):
  - Their IAM "applies to any object within the bucket that uses the managed folder path as a
    prefix", including objects that already exist.
  - Creating one requires `roles/storage.folderAdmin` "on the bucket".
  - Nesting goes up to 15 levels, and permissions are additive.
  - You "can't delete a non-empty managed folder" unless `allowNonEmpty` is set.

**Firestore (vendor docs, updated 2026-10-15).**
- Data model (https://firebase.google.com/docs/firestore/data-model): "there may be a document
  located at `coll/doc/subcoll/subdoc` even though the document `coll/doc` no longer exists."
- Deleting data (https://firebase.google.com/docs/firestore/manage-data/delete-data): "Deleting a
  document does not delete its subcollections!" Also: "Non-existent parent documents appear in the
  console, but they don't appear in query results and snapshots."
- Rule structure (https://firebase.google.com/docs/firestore/security/rules-structure): "Security
  rules apply only at the matched path". Deeper paths need the opt-in recursive wildcard
  `{name=**}`.
- Rules can consult other documents with `get()`/`exists()`, capped at "10 for single-document
  requests and query requests" and "20 for multi-document reads, transactions, and batched
  writes" (https://firebase.google.com/docs/firestore/security/rules-conditions).
- Inference: a rule that grants child access from a parent document's owner field would let
  whoever creates a missing parent gain that access. Firestore has no built-in guard against this.

**Zanzibar / SpiceDB.**
- Zanzibar (USENIX ATC 2019, https://www.usenix.org/system/files/atc19-pang.pdf, Table 1) writes
  containment as a tuple, `doc:readme#parent@folder:A`. Clients "generate the tuples to write or
  delete".
- SpiceDB docs (`authzed/docs` `main`,
  https://authzed.com/docs/spicedb/concepts/relationships): "Object IDs must be **unique and
  stable** within the set of IDs for an Object Type".
- Relationships "can be stored solely in SpiceDB". The page has no rule about which principal may
  attach a child to a parent, because that is the application's policy.

**Kubernetes HNC.** Source: `kubernetes-retired/hierarchical-namespaces`,
`docs/user-guide/concepts.md`. The repository was archived on 2025-04-17.
- A subnamespace needs "only … some narrow permissions in the parent namespace" (l. 202).
- To change a namespace N's parent from A to B (l. 524-531):
  > "You must be the admin of the highest namespace that will _no longer_ be an ancestor of
  > namespace N after this change, in order to confirm that you are happy to lose your privileges
  > in namespace N."
  > "You must be the admin of namespace B, in order to acknowledge that sensitive objects from B
  > may be copied into namespace N."
- Being "the admin of a child namespace but _not_ its parent, you may not change the parent of
  your namespace".
- "If an anchor exists but the subnamespace is missing or incorrect, the anchor will have its
  `status.state` set to `Conflict`; deleting a conflicted anchor will not delete the subnamespace"
  (l. 716-718). An anchor does not adopt an existing namespace.
- The admission controller refuses a propagation-exception change that would overwrite descendant
  objects, "and will identify the objects that would have been overwritten" (l. 421-423). The
  caller here already administers an ancestor.

**npm (vendor docs).**
- https://docs.npmjs.com/cli/v11/using-npm/scope: "Each npm user/organization has their own scope,
  and only you can add packages in your scope."
- https://docs.npmjs.com/about-scopes: users and organizations "are granted a scope that matches
  your user or organization name".
- Disputes (https://docs.npmjs.com/policies/disputes): "It is against npm's Terms of Use to publish
  a package, register a username or an organization name simply for the purposes of reserving it
  for future use." Also: "We do not transfer package, organization, or username ownership simply
  because another user wants the name."

**DNS (spec).**
- RFC 1034 §4.2: "Once an organization controls its own zone it can unilaterally change the data
  in the zone, grow new tree sections connected to the zone, delete existing nodes, or delegate
  new subzones under its zone."
- §4.2.2: "the first step is to identify the proper parent zone, and get the parent zone's owners
  to agree to the delegation of control."

**GCP resource hierarchy (vendor docs, updated 2026-10-13).**
- Creating a folder needs "the **Folder Admin** or **Folder Creator** role at the parent level",
  and "The folder must be empty before you can delete it"
  (https://docs.cloud.google.com/resource-manager/docs/creating-managing-folders).
- Moving a project needs "`resourcemanager.projects.update` on the project" and
  "`resourcemanager.projects.move` on the source folder and the destination". Directly attached
  policies "will move with it", while inherited ones change
  (https://docs.cloud.google.com/resource-manager/docs/moving-projects-folders).

**ZooKeeper (docs and source).**
- Programmer's Guide 3.9 (https://zookeeper.apache.org/doc/current/zookeeperProgrammers.html):
  "ACLs are not recursive", and CREATE means "you can create a child node".
- `ZooKeeper.java` (`master`, l. 1391-1392 and 1667-1668): "If the parent node does not exist in
  the ZooKeeper, a KeeperException with error code KeeperException.NoNode will be thrown", and
  "KeeperException.NotEmpty will be thrown if the node has children."

### Is "the parent must exist, plus parent-granted creation" the dominant end state?

The evidence splits by kind of namespace:

- **Real hierarchies** (POSIX, ADLS Gen2's ACL model, WebDAV, ZooKeeper, GCP folders, DNS, HNC
  subnamespaces): every one requires the parent to exist and puts the creation permission on the
  parent. In these systems the situation ADR-0118 guards against cannot arise: a parent cannot be
  created above children that already exist, because the children could not have been created
  without it, and the parent cannot be removed while it has children (or removal cascades).
- **Flat or virtual hierarchies**:
  - S3 directory buckets and GCS HNS auto-create parents, but they make squatting moot by
    removing per-object ownership (ACLs disabled, uniform access).
  - GCS managed folders let you add authority over a prefix of existing objects only with a
    bucket-level privilege.
  - Firestore and SpiceDB leave the question to the application, and Firestore has no built-in
    guard.
- **Attaching an existing node to a new parent** (HNC reparenting, GCP project moves): both sides
  must consent.

In this sample I found no system that does what ADR-0118 D1 does: keep implicit or wildcard
parent creation, and refuse the creation of a parent based on who owns its existing
descendants. The nearest analogs are HNC (both-side consent, and an anchor goes to `Conflict`
rather than adopting) and GCS managed folders (a privileged act is required). That makes "parent
must exist plus parent-granted creation" dominant among true hierarchies, but not across the whole
sample. The flat systems mostly avoid the problem by having no per-object owners, not by requiring
parents.

---

## B3. Authority bound to a container that outlives it; re-creation

> Authority bound to a container that outlives it, and re-creation: IAM on a deleted then
> re-created GCS bucket; Kubernetes RoleBindings when a namespace is deleted and re-created; S3
> bucket policies after delete and re-create; SpiceDB tuples naming a deleted object;
> ZooKeeper/etcd; the GCP resource hierarchy. Do they cascade, revoke or re-attach? Can a former
> owner re-create a parent while others' children remain, and is there a tombstone or former-owner
> exemption?

| System | What the authority is bound to | When the container is deleted | When it is re-created under the same name | Can it be deleted while others' children remain? |
|---|---|---|---|---|
| GCS bucket IAM | bucket metadata | goes with the bucket. A soft-delete restore brings IAM back | the name is reusable by anyone, and **reuse blocks restore** | via the API, only when empty. Console and CLI delete the contents too |
| GCP IAM principals | either the **name** or the **UID**, chosen by principal type | the name form persists, the UID form does not | the name form **re-attaches**, the UID form does not | n/a |
| GCP service accounts | UID, shown in the binding | binding becomes `deleted:…?uid=…`, purged within 60 days | a new SA with the same name does **not** inherit | n/a |
| GCP projects / folders | the resource | project: 30-day soft delete | project IDs are **never reusable** | a folder must be empty |
| Kubernetes namespace | RoleBinding inside it | **cascades** (tested) | a new namespace starts empty (tested) | no: deletion takes everything |
| Kubernetes ClusterRoleBinding to `system:serviceaccount:ns:name` | the **name string** | **survives** (tested) | **re-attaches** to a new SA with a new UID (tested) | n/a |
| S3 bucket (general purpose) | bucket policy (a bucket subresource) | no AWS doc found that says so explicitly (see below) | any account may re-create the name, and "potentially receive requests intended for the deleted bucket" | only when empty |
| AWS IAM trust/resource policy | role/user ARN, converted to a unique ID on save | stops applying | does **not** re-attach. `aws:PrincipalArn` conditions **do** | n/a |
| SpiceDB / Zanzibar | tuples naming an object ID | nothing happens: tuples stay until the application deletes them | stale tuples apply to the new object (inference) | n/a |
| ZooKeeper | per-znode ACL, not recursive | goes with the node | the new node carries whatever ACL its creator sets | no (`NotEmpty`) |
| etcd | role grants over key ranges | independent of key existence (inference) | the grants still apply | flat: there is no parent |
| Firestore | rules by path | rules are by path, not by document | rules apply again to any new document at that path | **yes**: subcollections survive the parent's deletion |

### Evidence

**GCP / GCS (vendor docs).**
- `ResourcePolicyMember`
  (https://docs.cloud.google.com/dotnet/docs/reference/Google.Cloud.Iam.V1/latest/Google.Cloud.Iam.V1.ResourcePolicyMember):
  - `IamPolicyNamePrincipal`: "If a resource is deleted and recreated with the same name, the
    binding will be applicable to the new resource".
  - `IamPolicyUidPrincipal`: "…will not be applicable to the new resource".
- Service accounts (https://docs.cloud.google.com/iam/docs/service-accounts-delete-undelete,
  updated 2026-10-13): a deleted account's bindings show a "`deleted:` prefix and a
  `?uid=NUMERIC_ID` suffix", purged after at most 60 days. A new account with the same name "is
  treated as a separate identity; it does not inherit the roles".
- Restoring a soft-deleted bucket (https://docs.cloud.google.com/storage/docs/use-soft-deleted-buckets)
  brings back "The original bucket metadata, including IAM policies, custom metadata, and tags…
  excluding managed folders". It needs `storage.buckets.restore` at the project level.
- "A soft-deleted bucket can only be restored if there is no live bucket with the same name. If
  you or anyone else creates a bucket with the same name…, you cannot restore… until the new
  bucket is deleted."
- Deleting buckets (https://docs.cloud.google.com/storage/docs/deleting-buckets): "When you use
  the JSON API, your bucket must be empty before you can delete it". The console deletes
  "resources within the bucket" as well.
- Projects (https://docs.cloud.google.com/resource-manager/docs/creating-managing-projects): a
  project ID "cannot be in use or previously used; this includes deleted projects", and "After
  project creation, the project ID is permanent". Soft-deleted projects "are fully deleted after
  30 days."

**Kubernetes.**
- Tested on k3d `dev`, v1.35.5+k3s1, in a throwaway namespace `zz-board-b3-tmp` that I removed
  afterwards:
  - The namespaced RoleBinding was deleted with the namespace. After re-creation,
    `auth can-i create configmaps` returned no.
  - A ClusterRoleBinding to `zz-board-b3-tmp/bot` survived the namespace deletion. `can-i` stayed
    "yes" even while the SA was absent.
  - The binding re-attached to a new SA with a new UID (`23e149e0…` became `6b8f63ec…`).
- Docs:
  - Namespace task page (`kubernetes/website`, `tasks/administer-cluster/namespaces.md`): "This
    deletes _everything_ under the namespace!" The deletion is asynchronous ("Terminating").
  - RBAC (https://kubernetes.io/docs/reference/access-authn-authz/rbac/): "Kubernetes represents
    usernames as strings", and service accounts are `system:serviceaccount:` names.
  - Owners and dependents
    (https://kubernetes.io/docs/concepts/overview/working-with-objects/owners-dependents/): "A
    valid owner reference consists of the object name and a UID".

**AWS (vendor docs).**
- Bucket namespaces (https://docs.aws.amazon.com/AmazonS3/latest/userguide/gpbucketnamespaces.html):
  - "When you delete a global general purpose bucket, the bucket name becomes available again…
    for anyone to re-create".
  - "another AWS account… can use the same bucket name… and can therefore potentially receive
    requests intended for the deleted bucket".
  - Account regional namespaces, announced 2026-03-12
    (https://aws.amazon.com/about-aws/whats-new/2026/03/amazon-s3-account-regional-namespaces):
    "These buckets can never be re-created by another account."
- DeleteBucket (https://docs.aws.amazon.com/AmazonS3/latest/API/API_DeleteBucket.html): "All
  objects (including all object versions and delete markers) in the bucket must be deleted before
  the bucket itself can be deleted."
- **Bucket policy after deletion:** I found no AWS page that explicitly says the bucket policy is
  deleted with the bucket. The only sources are re:Post answers advising users to "take note of…
  bucket policies… so you can quickly set them up on the new bucket"
  (https://repost.aws/questions/QUc83U5xHwRBaqel1DoBEYDg). Inference: the policy does not carry
  over. This is not verified, since I have no AWS account to test with.
- IAM Principal element
  (https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_policies_elements_principal.html):
  - A role ARN "transforms to the role's unique principal ID when you save the policy. This helps
    mitigate the risk of someone escalating their privileges by removing and recreating the
    role…".
  - In contrast: "Because AWS does not convert condition key ARNs to IDs, permissions granted to
    the role ARN persist if you delete the role and then create a new role with the same name."
- A counter-example outside AWS: apache/cloudstack#12173 (2025-12-02, closed). When account A
  deleted a MinIO bucket, A's MinIO access policy "remains intact". If account B then created a
  bucket with the same name, "account A may get access to it using saved Access+Secret Keys".

**SpiceDB / Zanzibar.**
- SpiceDB `ops/data/writing-relationships` (`authzed/docs` `main`): `DELETE` "Removes a
  relationship. If the relationship does not exist, the operation will silently succeed (no-op)".
  `DeleteRelationships` deletes in bulk by filter.
- Nothing deletes tuples when an application object goes away. Object IDs must be "unique and
  stable" (`concepts/relationships`). Inference: if an ID is reused, the old tuples apply to the
  new object.
- Zanzibar §2.2 calls this class of problem "new enemy". Example B, "Misapplying old ACL to new
  content", concerns ordering ACL updates against content updates, which Zanzibar solves with
  zookies (snapshot timestamps). It does not solve ID reuse.

**etcd (docs v3.6).**
- "The store's logical view is a flat binary key space"
  (https://etcd.io/docs/v3.6/learning/data_model/).
- "Roles are granted access to a single key or a range of keys". A prefix grant "is equal to the
  range [/foo/, /foo0)" (https://etcd.io/docs/v3.6/op-guide/authentication/rbac/). This is the
  same byte range as ADR-0118 D3's probe `X/`..`X0`.
- The docs say nothing on whether grants depend on keys existing.

**ZooKeeper.** Container nodes (3.5.3+): "When the last child of a container is deleted, the
container becomes a candidate to be deleted", so clients "should be prepared to get
KeeperException.NoNodeException when creating children inside of container znodes" (Programmer's
Guide).

### The two sub-questions

**Can a former owner re-create a parent while others' children remain?** In this sample, only
where the parent carries no authority by construction (flat S3 keys, etcd) or where children
outlive a deleted parent (Firestore). Everywhere else, deleting the container either requires it to
be empty or cascades: GCS and S3 buckets via the API, GCP folders, ZooKeeper, POSIX, WebDAV, and
Kubernetes namespaces. The state "parent gone, others' children remain" is then unreachable.

**Tombstones and exemptions.** I found tombstone-like mechanisms but no former-owner exemption.

- Permanent non-reuse of names: GCP project IDs.
- UID pinning, so a re-created same-name object gets nothing:
  - GCP UID principals;
  - service-account `deleted:…?uid=` bindings;
  - AWS IAM principal IDs;
  - Kubernetes `ownerReferences` (name and UID).
- Name binding that re-attaches by design: the GCP name principal, AWS `aws:PrincipalArn`, and
  Kubernetes subject strings (tested).
- Restore windows that give the former owner no name reservation: GCS soft delete, where anyone's
  re-creation blocks the restore.
- Per-account namespaces that stop other accounts from re-creating a name: S3 account regional
  namespaces.

No sampled system lets the former owner of a deleted parent re-create it above other principals'
surviving children.

---

## B4. 409 or 403 for a refusal caused by other resources' state

> 409 or 403 for a refusal caused by other resources' state: RFC 9110 §15.5.10; WebDAV RFC 4918
> §9.3.1/§9.7.1/§9.8.5. How do Google AIP-193 (`ErrorInfo.reason`), GitHub and Stripe word conflicts
> caused by resources the caller cannot see, without creating an existence oracle?

### The status-code texts (spec)

**RFC 9110.**
- §15.5.10 (409): "the request could not be completed due to a conflict with the current state of
  the target resource. This code is used in situations where the user might be able to resolve
  the conflict and resubmit the request. The server SHOULD generate content that includes enough
  information for a user to recognize the source of the conflict."
- §15.5.4 (403): "…the client SHOULD NOT automatically repeat the request with the same
  credentials… An origin server that wishes to "hide" the current existence of a forbidden target
  resource MAY instead respond with a status code of 404 (Not Found)."

**RFC 4918.**
- §9.3.1 (MKCOL): 403 when the location or the parent cannot accept members. 409 when
  intermediate collections are missing.
- §9.7.1 (PUT): 409 for a missing parent (quoted in B2).
- §9.8.5 (COPY): the same 409 text, 403 "The operation is forbidden", and 412 for `Overwrite: F`.
- §16, on precondition and postcondition codes: "The most common response status codes are 403
  (Forbidden) if the request should not be repeated because it will always fail, and 409
  (Conflict) if it is expected that the user might be able to resolve the conflict and resubmit
  the request." Each condition is a machine-readable XML element.

**Related WebDAV texts.**
- RFC 3253 §1.6 says the same with a MUST: "MUST be either 403… or 409…".
- RFC 3744 §8.1.1: an ACL precondition failure gives "403 (Forbidden) or 409 (Conflict)".

Taken together, in the WebDAV family the choice between 403 and 409 follows **whether the client
can fix the cause**, not **whose state caused it**.

**RFC 9457 §5**: "Risks include leaking information that can be exploited to compromise the system,
access to the system, or the privacy of users of the system."

### How the named vendors word it

**Google AIP-193 (https://google.aip.dev/193, changelog through 2024-10-18).**
- `ErrorInfo.reason` is "at most 63 characters and match… `[A-Z][A-Z0-9_]+[A-Z0-9]`".
- "Services must use the same (reason, domain) pair for the same error".
- "Permission must be checked prior to checking if the resource or parent exists."

**Google AIP-211 (https://google.aip.dev/211).**
- Authorization is checked before validation.
- On failure the service returns `PERMISSION_DENIED` with the message "Permission '{p}' denied on
  resource '{r}' (or it might not exist)".
- The AIP argues against using 404 for permission failures.

**`google.rpc.Code`** (`googleapis/google/rpc/code.proto`).
- `FAILED_PRECONDITION` (HTTP 400) covers cases like "the directory to be deleted is non-empty",
  and says the client "should not retry until the system state has been explicitly fixed".
- `ABORTED` and `ALREADY_EXISTS` map to 409.
- `PERMISSION_DENIED` "does not imply the request is valid or the requested entity exists".

In short, Google avoids the oracle by **ordering**: check permission first and return the same
denial whether or not the resource exists. Its canonical code for "other state blocks this"
is a 400-class precondition, not a 409.

**GitHub (https://docs.github.com/en/rest/using-the-rest-api/troubleshooting-the-rest-api).**
- GitHub returns 404 rather than 403 "to avoid confirming the existence of private repositories".
- Its 422 "Validation Failed" carries codes such as `already_exists`: "Another resource has the
  same value as one of your parameters".
- GitHub's docs say nothing about conflicts caused by resources the caller cannot see.

**Stripe (vendor docs).**
- https://docs.stripe.com/api/errors: 409 "The request conflicts with another request (perhaps due
  to using the same idempotent key)".
- https://docs.stripe.com/error-codes: `resource_missing`, "Either the resource doesn't exist, or
  an ID for a different resource has been provided". That wording makes no existence claim across
  accounts. `resource_already_exists` covers user-chosen IDs within the account's own namespace.
- The HTTP status for `resource_already_exists` is not documented.

**An extra data point, tested on Kubernetes v1.35.5+k3s1 and cleaned up.**
- A user with only `create namespaces` and no `get` tried to create `kube-system`, which exists.
- With create permission: `409 Conflict`, `AlreadyExists: namespaces "kube-system" already exists`.
- Without create permission: `403 Forbidden`.
- So Kubernetes accepts a one-bit existence oracle for anyone allowed to create. It checks
  authorization first, as AIP-193 prescribes, and then reveals the conflict.

### Answer

None of the three named vendors documents wording for "a conflict caused by resources you cannot
see". Three oracle-avoidance techniques do appear:

1. Authorization before existence, with one denial for both cases: AIP-193, AIP-211, and
   Kubernetes as tested.
2. Hedged wording that claims nothing about existence: AIP-211 "(or it might not exist)", and
   Stripe `resource_missing`.
3. 404 in place of 403: GitHub, and RFC 9110 §15.5.4's MAY.

Where a conflict is reported to a principal already allowed to create (Kubernetes
`AlreadyExists`, GitHub `already_exists`, S3 `BucketAlreadyExists`), the systems accept a one-bit
oracle and do not name the other party. ADR-0118 D4's wording ("objects owned by another principal
exist under the path", naming no objects or owners) matches that pattern.

On the code itself, the RFC 4918 §16 criterion is "can the client resolve it". Under D1 the client
cannot resolve an ancestor-claim refusal alone. Only the descendants' owner or the operator can,
which the board may weigh against §15.5.10's "might be able to resolve". Google's taxonomy would
make it `FAILED_PRECONDITION` (HTTP 400). This paragraph reports the criteria and draws no
conclusion.

---

## B5. One-shot read-only integrity audits

> One-shot read-only integrity audits in self-hosted servers: boot env var, CLI subcommand (Vault
> `operator diagnose`, Mastodon `tootctl`, GitLab `gitlab:check`) or admin endpoint? How do they
> avoid running on every cluster node?

| Tool | Mechanism | Read-only? | With the server running? | Multi-node guidance |
|---|---|---|---|---|
| Vault `operator diagnose` | CLI | **no**: writes a probe value | "safely regardless of the state" (may mislead while running) | n/a: the operator runs it where needed |
| Mastodon `tootctl` | CLI (`RAILS_ENV=production bin/tootctl`) | depends on the subcommand; `fix-duplicates` is destructive | `fix-duplicates`: "Mastodon has to be stopped" | the chart runs migrations as Helm-hook Jobs |
| GitLab `gitlab:check` and integrity Rake tasks | CLI (Rake) | checks report; repairs are separate (dry-run by default) | yes | "must be run from your application server"; Kubernetes: `kubectl exec` into the toolbox pod |
| GitLab migrations (for contrast) | runs at reconfigure / boot | no | n/a | one **deploy node**; others set `auto_migrate = false`; Rails takes an **advisory lock** |
| Gitea `doctor check` | CLI | repairs only with `--fix` | not stated | not stated |
| Nextcloud code integrity | automatic at install and update, an admin-page "Rescan", and `occ integrity:check-*` | yes | yes | not stated |
| Elasticsearch `index.shard.check_on_startup` | per-index **setting**, checked at shard open | yes, but it blocks a corrupt shard from opening | at startup | runs per shard, wherever the shard opens |
| PostgreSQL `pg_amcheck` | CLI against a live database | not stated as read-only; `--install-missing` writes | yes; `--parent-check`/`--rootdescend` block DML | n/a |

### Evidence

- **Vault** (https://developer.hashicorp.com/vault/docs/commands/operator/diagnose):
  - It "should be used primarily when vault is down or partially inoperational", and "can be used
    safely regardless of the state vault is in".
  - The storage check "will try to write a dud value, named `diagnose/latency/<uuid>`".
  - Output takes `-format` table, json or yaml. Each line is prefixed "[ success ]", "[ warning ]"
    or "[ failure ]". The page lists no exit codes.
- **Mastodon** (https://docs.joinmastodon.org/admin/tootctl/):
  - `tootctl maintenance fix-duplicates` (since 3.3.0) will "Fix corrupted database indexes that
    may have been caused due to changing collation rules". "Mastodon has to be stopped to run this
    task, which will take a long time and may be destructive."
  - The official chart (`mastodon/chart`, `templates/_db-migrate.tpl:7-45`) runs migrations as a
    `kind: Job` with `helm.sh/hook: pre-install`, `pre-upgrade` and `post-install,post-upgrade`,
    `hook-delete-policy: before-hook-creation,hook-succeeded`, and `restartPolicy: Never`.
- **GitLab:**
  - Maintenance Rake tasks (https://docs.gitlab.com/administration/raketasks/maintenance/):
    `gitlab:check` "checks that each component was set up according to the installation guide and
    suggests fixes". "This command must be run from your application server and doesn't work
    correctly on component servers like Gitaly". On Kubernetes:
    `kubectl exec -it <toolbox-pod-name> -- sudo gitlab-rake gitlab:check`. `SANITIZE=true` omits
    project names from the output.
  - Integrity checks (https://docs.gitlab.com/administration/raketasks/check/): `gitlab:git:fsck`,
    `gitlab:artifacts:check`, `gitlab:lfs:check`, `gitlab:uploads:check` and
    `gitlab:doctor:secrets` take `BATCH`, `ID_FROM`, `ID_TO` and `VERBOSE`. By default they report
    counts, and with `VERBOSE` they list "failures… individually, rather than being summarized".
  - Zero-downtime upgrades (https://docs.gitlab.com/update/zero_downtime/): "the best approach is
    by using the deploy node". The other nodes set `gitlab_rails['auto_migrate'] = false`. "Rails
    uses an advisory lock when attempting to run a migration to prevent concurrent migrations from
    running on the same database."
- **Gitea** (https://docs.gitea.com/administration/command-line): "Diagnose and potentially fix
  problems with the current Gitea instance". It supports `--list`, `--all`, `--default` and
  `--run`. "Some problems can be automatically fixed by passing the `--fix` option."
- **Nextcloud** (https://docs.nextcloud.com/server/latest/admin_manual/issues/code_signing.html):
  "Rescans are triggered at installation, and by updates". There is a "Rescan…" link on the admin
  page, and the CLI commands are `occ integrity:check-core` and `occ integrity:check-app $appid`.
  Results show on the admin Overview.
- **Elasticsearch**
  (https://www.elastic.co/docs/reference/elasticsearch/index-settings/index-modules): "Expert users
  only. This setting enables some very expensive processing at shard startup and is only ever
  useful while diagnosing a problem in your cluster. If you do use it, you should do so only
  temporarily and remove it once it is no longer needed."
- **PostgreSQL 18** (https://www.postgresql.org/docs/current/app-pgamcheck.html): the B-tree
  `--parent-check`/`--rootdescend` options "require relatively strong relation-level locks…
  These checks are the only checks that will block concurrent data modification".
- **Helm hooks** (https://helm.sh/docs/topics/charts_hooks/): the documented use cases include
  "Execute a Job to back up a database before installing a new chart". `pre-upgrade` "Executes on
  an upgrade request after templates are rendered, but before any resources are updated".

### restact and stackumi context (source)

- `restactd` has no CLI subcommands: `host/src/main.rs:9-11` only calls `restactd::run_default()`.
  Its one mode switch is an environment variable, `RESTACT_WORKER` (`host/src/lib.rs:374`), which
  re-execs the same binary. That is why D11 has to say "server process only".
- Precedent for one node per cluster: the PostgreSQL prune is "Leader-elected… each tick a node
  `pg_try_advisory_lock`s a fixed key… only the winner prunes (the rest skip)"
  (`host/src/pg/mod.rs:313-347`; `docs/configuration.md:39-40`).
- Admin endpoints exist and are gated by matcher env vars: `RESTACT_ADMIN_RESET` and
  `RESTACT_ADMIN_CHECKPOINT` (`docs/configuration.md:417-418`).
- The stackumi chart runs **one** host replica with `strategy: Recreate` over one RWO volume:
  `../stackumi/deploy/helm/stackumi/templates/deployment-host.yaml:2-22`.

### Answer

- In this sample, **CLI subcommands dominate** for operator-invoked audits (Vault, Mastodon,
  GitLab, Gitea, `pg_amcheck`).
- **Boot-time checks** appear where the check is inherently local or tied to install and upgrade:
  Elasticsearch per shard, Nextcloud at install and update. Elastic explicitly marks theirs as
  temporary and for experts only.
- **Admin-UI or endpoint** re-runs: Nextcloud's "Rescan".
- I found no example of a boot env var that triggers a whole-database, read-only, cluster-wide
  audit. That is what D11 proposes.
- Mechanisms seen for keeping work off every node:
  1. The operator chooses where to run a CLI (GitLab: "application server" or toolbox pod).
  2. A designated deploy node, with others disabled by config (GitLab `auto_migrate = false`).
  3. A database advisory lock (Rails migrations; restact's own PG prune).
  4. An orchestrator one-off Job or Helm hook (the Mastodon chart).
- Inference: a boot env var set in a shared pod template would run on every replica unless it is
  paired with one of mechanisms 2 to 4.

---

## B6. Explicit per-request break-glass bypasses

> Explicit per-request break-glass admin bypasses that need both a privileged principal and an
> explicit request signal: S3 Object Lock `x-amz-bypass-governance-retention` plus
> `s3:BypassGovernanceRetention`, and Kubernetes impersonation headers. How are they audited?

### S3 Object Lock, governance mode

Source: vendor docs, https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html.

**Both parts are required.** "To override or remove governance-mode retention settings, you must
have the `s3:BypassGovernanceRetention` permission and must explicitly include
`x-amz-bypass-governance-retention:true` as a request header with any request that requires
overriding governance mode."

**The console supplies the signal by default.** "By default, the Amazon S3 console includes the
`x-amz-bypass-governance-retention:true` header. If you try to delete objects protected by
*governance* mode and have the `s3:BypassGovernanceRetention` permission, the operation will
succeed." In the console, the explicit signal reduces to the permission alone.

**Compliance mode has no bypass.** "In *compliance* mode, a protected object version can't be
overwritten or deleted by any user, including the root user in your AWS account."

**Audit** (https://docs.aws.amazon.com/AmazonS3/latest/userguide/cloudtrail-logging-s3-info.html):
- Object operations are CloudTrail **data events**: "By default, CloudTrail doesn't log data
  events", and they cost extra.
- `PutObjectRetention` is recorded as `PutObjectLockRetention`, with `objectRetentionInfo` in
  `additionalEventData`.
- I found **no primary source** saying whether the bypass header itself appears in a
  `DeleteObject` event's `requestParameters`. The audit trail for "a bypass happened" is not
  established.

**A reimplementation that got it wrong.** CVE-2023-25812 (NVD, published 2023-02-21): MinIO
"do[es] not correctly honor a `Deny` policy on ByPassGoverance… the request will be honored and an
object under governance would be incorrectly deleted."

### Kubernetes impersonation

Source: `kubernetes/website` `main`, `reference/access-authn-authz/user-impersonation.md`.

**Headers:** `Impersonate-User`, `Impersonate-Uid`, `Impersonate-Group` and
`Impersonate-Extra-(name)`. In kubectl these are `--as`, `--as-group`, `--as-uid` and
`--as-user-extra`.

**The flow:** "API server authenticates the user. API server ensures the authenticated users have
impersonation privileges. Request user info is replaced with impersonation values. Request is
evaluated, authorization acts on impersonated user info."

**The privilege:** the requester needs the `impersonate` verb on the attribute kind ("user",
"uid", "group", …).

**Classic impersonation is unscoped.** "With the **impersonate** verb, impersonation cannot be
limited or scoped… you can perform any action that user can perform across all resources and
namespaces."

**Constrained impersonation** "requires **two separate permissions**": one to impersonate the
identity, and one for specific actions while impersonating (`impersonate-on:<mode>:<verb>`).
- Feature gate `ConstrainedImpersonation`: alpha in 1.35, **beta and on by default from 1.36**.
- Source: `kubernetes/website`, `feature-gates/ConstrainedImpersonation.md`.

**Audit** (`kubernetes/apiserver`, `pkg/apis/audit/v1/types.go`):
- `User` is "Authenticated user information", meaning the impersonator.
- `ImpersonatedUser` is "Impersonated user information".
- `AuthenticationMetadata.ImpersonationConstraint` is "the verb associated with the constrained
  impersonation mode that was used… only set when constrained impersonation was used".
- So every impersonated request is recorded with both identities.

Kubernetes impersonation **switches identity**: the request is authorized as the impersonated
user. It does not bypass a check. The closer structural analog to a guard bypass is S3 governance.

### Other examples of the same pattern (privilege plus explicit signal, or one of the two)

- **GCS:** `overrideUnlockedRetention=true` "Required to be set to true if the operation… reduces
  the retainUntilTime, or removes the retention configuration". It also needs
  `storage.objects.overrideUnlockedRetention`
  (https://docs.cloud.google.com/storage/docs/json_api/v1/objects/patch). Both parts.
- **AWS KMS:** `BypassPolicyLockoutSafetyCheck` (default false), "Setting this value to true
  increases the risk that the KMS key becomes unmanageable. Do not set this value to true
  indiscriminately" (https://docs.aws.amazon.com/kms/latest/APIReference/API_PutKeyPolicy.html).
  It is a signal with no separate permission beyond `kms:PutKeyPolicy`.
- **S3:** `x-amz-confirm-remove-self-bucket-access` on PutBucketPolicy is likewise a confirmation
  signal with no separate permission (https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutBucketPolicy.html).
- **GitHub rulesets:** bypass is granted to roles, teams or apps
  (https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets).
  - The "For pull requests only" option requires the actor to open a pull request, "creating a
    clear trail of their changes in the pull request and audit log"
    (https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/creating-rulesets-for-a-repository).
  - Rule Insights list actions that "bypassed one or more rulesets" (GHES 3.16+ docs).
  - I found no primary source on whether an "Always allow" push from the CLI bypasses with no
    explicit act.
- **A counter-example, where privilege alone suffices:**
  - PostgreSQL: "Superusers and roles with the `BYPASSRLS` attribute always bypass the row
    security system" (https://www.postgresql.org/docs/current/ddl-rowsecurity.html).
  - `row_security = off` makes queries fail rather than return filtered rows, but "has no effect
    on roles which bypass every row security policy"
    (https://www.postgresql.org/docs/current/runtime-config-client.html).

### Answer

- **Both parts required:** S3 governance bypass and GCS `overrideUnlockedRetention`. In S3's own
  console, though, the signal is sent by default.
- **Signal only:** KMS and the S3 self-lockout confirmation.
- **Privilege only:** PostgreSQL `BYPASSRLS`, and, as written, ADR-0118 D1's operator exemption,
  which keys on the principal plus "direct request" and has no request signal.
- **Audit:**
  - Kubernetes records both identities on every impersonated request (`user` and
    `impersonatedUser`), plus the constraint verb.
  - S3 records object operations only if data events are enabled. Whether the bypass header is
    captured is not established.
  - GitHub records bypasses in Rule Insights and the audit log.

---

## Adjacent facts the board did not ask about

1. **restact#370 is confirmed from the code.**
   - `host/src/registry.rs:585-592` claims "A genuine tie at one level is impossible", but the
     crossed pair ties at two literal segments each.
   - `most_specific` (`:601-611`) uses `max_by_key`, which returns the **last** of equal maxima.
     I tested this on rustc 1.99.0: `[("first",2),("second",2)]` gives `"second"`.
   - The doc comment at `:597-600` says the registry is rebuilt from a HashMap-ordered manifest
     on every worker. So the winner on a tie depends on iteration order. Inference, not tested:
     it can differ between the in-process and isolation backends.
2. **D8's "the order is total" claim holds for today's grammar only.** `parse_pattern`
   (`registry.rs:563-575`) has just two segment kinds: a literal, or a whole-segment `{…}`
   wildcard, with names normalized to `{id}`. Inference: if catch-all or partial-segment
   wildcards are ever added, the totality argument needs revisiting. ASP.NET and matchit both
   have extra tiers for those.
3. **Spring and ASP.NET split sorting from selection.** Their sort comparators fall back
   deterministically (pattern string, registration order), but request-time selection reports
   ambiguity (`IllegalStateException`, `AmbiguousMatchException`). Neither rejects the crossed
   pair at registration. Go does.
4. **For memo A (PostgreSQL collation):** Mastodon ships `tootctl maintenance fix-duplicates`
   specifically because collation changes corrupted unique indexes. It requires downtime.
5. **For memo A as well:** etcd's prefix permission is exactly the byte range `[/foo/, /foo0)`,
   the same `X/`..`X0` range D3 uses for its probe. In a byte-ordered store that range is
   unambiguous. Under a non-C collation it is not, which memo A covers.
6. **Authority by name versus by UID.** Kubernetes ClusterRoleBindings re-attach to a re-created
   service account by name (tested). AWS converts principal ARNs to IDs, but `aws:PrincipalArn`
   conditions persist by name. GCP offers both forms explicitly. restact `$owner` and matcher
   grants are subject strings. Inference: they behave like the name-bound forms if a subject is
   ever re-issued to a different person by the identity provider.
7. **S3 account regional namespaces (2026-03-12)** are AWS's own fix for bucket-name re-creation
   squatting. AWS moved to a per-account namespace instead of adding a guard.
8. **HNC is archived** (2025-04-17). Its reparenting rules are the clearest documented
   "consent from both sides" model, but the project no longer evolves.
9. **The Kubernetes AlreadyExists oracle** (B4, tested) shows a mainstream API accepting a one-bit
   existence leak to any principal allowed to create.
10. **A stackumi deployment runs one host replica** (`Recreate`, FsStore). D11's audit would run
    once there. A multi-node PostgreSQL deployment that sets the variable on every node would run
    the audit on every node unless D11 adds a lock (inference). restact already has the advisory
    lock pattern (adjacent to `host/src/pg/mod.rs:313`).
11. **The S3 console sends the governance-bypass header by default.** This is the one documented
    case in this sample where a "both parts required" design reduced to "privilege only" in
    practice.
