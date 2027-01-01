import assert from "node:assert/strict";
import { after, before, describe, it } from "node:test";
import { createClient, relayTransport, TingError, type TingClient } from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";
import { startDaemon, type TestDaemon } from "./harness.js";

describe("ting-core client against real tingd", () => {
  let daemon: TestDaemon;
  let token: string;
  let alice: TingClient;
  let bob: TingClient;
  let aliceActorId: string;
  let bobActorId: string;
  let mainTingId: string;

  before(async () => {
    daemon = await startDaemon("ting-core-client-");
    token = await daemon.issueToken("client-suite");

    alice = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:alice",
        keys: generateKeys(),
      }),
    });
    bob = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:bob",
        keys: generateKeys(),
      }),
    });
  });

  after(async () => {
    await daemon.stop();
  });

  it("me.update, me.get, and actors.list manage actor identity and profiles", async () => {
    const updated = await alice.me.update({
      name: "Alice",
      description: "Primary test actor",
      kind: "human",
    });
    assert.equal(updated.name, "Alice");
    assert.equal(updated.description, "Primary test actor");
    assert.equal(updated.kind, "human");
    assert.equal(updated.protected, true);
    assert.match(updated.actor_id, /^iam-/);
    aliceActorId = updated.actor_id;

    const bobStatus = await bob.me.update({
      name: "Bob",
      description: "Peer test actor",
      kind: "agent",
    });
    bobActorId = bobStatus.actor_id;

    const me = await alice.me.get();
    assert.equal(me.actor_id, aliceActorId);
    assert.equal(me.connected, false);

    const joinsOnly = await alice.me.get({ view: "joins" });
    assert.equal(joinsOnly.actor_id, aliceActorId);
    assert.ok(Array.isArray(joinsOnly.joined));

    const actors = await alice.actors.list({ filter: "all" });
    assert.ok(actors.items.some((a) => a.actor_id === aliceActorId && a.name === "Alice"));
    assert.ok(actors.items.some((a) => a.actor_id === bobActorId && a.name === "Bob"));
    assert.equal(actors.next, null);
  });

  it("tings CRUD (create, list, get, update, archive) and join/leave", async () => {
    const created = await alice.tings.create({
      title: "Core Workspace",
      slug: "core-ws",
      description: "Integration workspace",
      welcome: "Welcome to core",
    });
    mainTingId = created.id;
    assert.match(created.id, /^t-/);
    assert.equal(created.slug, "core-ws");
    assert.equal(created.state, "live");

    const fetched = await alice.tings.get("core-ws");
    assert.equal(fetched.id, mainTingId);
    assert.equal(fetched.title, "Core Workspace");

    const updated = await alice.tings.update(mainTingId, {
      title: "Core Workspace v2",
      description: "Updated description",
    });
    assert.equal(updated.title, "Core Workspace v2");
    assert.equal(updated.description, "Updated description");

    // Create a second ting to test archive & list filtering.
    const disposable = await alice.tings.create({ title: "Disposable Ting" });
    const archived = await alice.tings.archive(disposable.id);
    assert.equal(archived.id, disposable.id);
    assert.equal(archived.state, "archived");

    const liveList = await alice.tings.list({ filter: "live" });
    assert.ok(liveList.items.some((t) => t.id === mainTingId));
    assert.ok(!liveList.items.some((t) => t.id === disposable.id));

    const archivedList = await alice.tings.list({ filter: "archived" });
    assert.ok(archivedList.items.some((t) => t.id === disposable.id));

    // Join & leave via scoped client (slug works).
    const tAlice = alice.in("core-ws");
    const tBob = bob.in(mainTingId);
    const joinedAlice = await tAlice.join();
    assert.ok(joinedAlice.joined.some((j) => j.id === mainTingId));

    const joinedBob = await tBob.join();
    assert.ok(joinedBob.joined.some((j) => j.id === mainTingId));

    const leftBob = await tBob.leave();
    assert.ok(!leftBob.joined.some((j) => j.id === mainTingId));
    // Rejoin Bob for remaining tests.
    await tBob.join();
  });

  it("exec, resources (meta, setFields, search, copy, archive, restore), and history", async () => {
    const t = alice.in(mainTingId);

    // Mutating exec
    const writeRes = await t.exec({
      script: [
        "mkdir -p /docs",
        "printf 'hello version one\\n' > /docs/guide.md",
        "printf 'extra note\\n' > /docs/notes.md",
      ].join("\n"),
      message: "Seed docs",
    });
    assert.equal(writeRes.exit_code, 0);
    assert.ok(writeRes.commit);

    const v1 = await t.history.current();
    assert.equal(v1.ting, mainTingId);
    assert.ok(v1.current >= 1);

    // Read-only exec
    const readRes = await t.exec({
      script: "cat /docs/guide.md",
      read_only: true,
    });
    assert.equal(readRes.exit_code, 0);
    assert.equal(readRes.stdout, "hello version one\n");

    // Nonzero exec returns a result, not an error, and commits nothing.
    const failedRes = await t.exec("printf 'dirty' > /docs/guide.md; echo 'boom' >&2; exit 7");
    assert.equal(failedRes.exit_code, 7);
    assert.match(failedRes.stderr, /boom/);
    assert.equal(failedRes.committed, false);

    // File was not modified by failed exec.
    const stillV1 = await t.exec({ script: "cat /docs/guide.md", read_only: true });
    assert.equal(stillV1.stdout, "hello version one\n");

    // Second version of /docs/guide.md
    await t.exec({
      script: "printf 'hello version two\\nsearchable-needle\\n' > /docs/guide.md",
      message: "Update guide",
    });
    const v2 = await t.history.current();
    assert.equal(v2.current, v1.current + 1);

    // resources.meta & setFields
    const meta1 = await t.resources.meta("/docs/guide.md");
    assert.equal(meta1.path, "/docs/guide.md");
    assert.equal(meta1.kind, "file");
    assert.match(meta1.id, /^res-/);

    const meta2 = await t.resources.setFields("/docs/guide.md", {
      fields: { title: "User Guide", status: "draft" },
      owner: bobActorId,
    });
    assert.equal(meta2.fields.title, "User Guide");
    assert.equal(meta2.fields.status, "draft");
    assert.equal(meta2.owner, bobActorId);
    assert.ok(meta1.created_ms > 0);
    assert.equal(meta2.created_ms, meta1.created_ms);
    assert.ok(meta2.updated_ms >= meta1.updated_ms);

    // resources.search
    const searchRes = await t.resources.search({
      text: "searchable-needle",
      scope: "/docs",
      ext: ["md"],
      kind: ["file"],
      owner: [bobActorId],
      sort: "created",
      reverse: true,
      created_since: "7d",
    });
    assert.equal(searchRes.items.length, 1);
    assert.equal(searchRes.items[0]?.created_ms, meta2.created_ms);
    assert.equal(searchRes.items[0]?.updated_ms, meta2.updated_ms);
    assert.equal(searchRes.items[0]?.path, "/docs/guide.md");

    // resources.copy
    const copyRes = await t.resources.copy({
      source: "/docs/guide.md",
      dest: "/docs/guide-copy.md",
      at: v1.current,
      message: "Copy v1",
    });
    assert.equal(copyRes.reference, `${mainTingId}:/docs/guide-copy.md`);
    const copiedContent = await t.exec({ script: "cat /docs/guide-copy.md", read_only: true });
    assert.equal(copiedContent.stdout, "hello version one\n");

    // history.changed, history.diff, history.show, history.versions
    const changed = await t.history.changed({
      glob: "/docs/**/*.md",
      since: 0,
      until: v2.current,
    });
    assert.ok(changed.items.some((c) => c.path === "/docs/guide.md"));

    const diff = await t.history.diff({
      glob: "/docs/guide.md",
      since: v1.current,
      until: v2.current,
    });
    assert.match(diff.diff, /-hello version one/);
    assert.match(diff.diff, /\+hello version two/);

    const shown = await t.history.show({ target: "/docs/guide.md", at: v1.current });
    assert.equal(shown.content, "hello version one\n");
    assert.equal(shown.at, v1.current);

    const versionsList = await t.history.versions("/docs/guide.md");
    assert.equal(versionsList.id, meta1.id);
    assert.equal(versionsList.deleted, false);
    assert.ok(versionsList.items.length >= 2);

    const oldestRev = versionsList.items[versionsList.items.length - 1]!.revision;
    const revContent = await t.history.versions("/docs/guide.md", { revision: oldestRev });
    assert.equal(revContent.content, "hello version one\n");

    // resources.restore back to oldest revision
    const restored = await t.resources.restore({
      target: "/docs/guide.md",
      revision: oldestRev,
    });
    assert.equal(restored.path, "/docs/guide.md");
    const restoredText = await t.exec({ script: "cat /docs/guide.md", read_only: true });
    assert.equal(restoredText.stdout, "hello version one\n");

    // resources.archive
    const archivedMeta = await t.resources.archive("/docs/notes.md");
    assert.equal(archivedMeta.archived, true);
  });

  it("subscriptions, messages (send, reply, list, get), and feed (list, get, poll)", async () => {
    const tAlice = alice.in(mainTingId);
    const tBob = bob.in(mainTingId);

    // Bob subscribes to /docs/**
    const sub = await tBob.subscriptions.add({
      target: "/docs/**",
      events: ["message"],
      because: "Watch doc discussions",
    });
    assert.match(sub.id, /^sub-/);
    assert.equal(sub.target, "/docs/**");

    const subs = await tBob.subscriptions.list({ matching: "/docs/guide.md" });
    assert.ok(subs.items.some((s) => s.id === sub.id));

    // Poll before any message returns null
    const emptyPoll = await bob.feed.poll({ ting: mainTingId });
    assert.equal(emptyPoll, null);

    // Alice sends a message to /docs/guide.md
    const sent = await tAlice.messages.send({
      to: ["/docs/guide.md"],
      tldr: "Please review guide",
      body: "Full review notes here",
    });
    assert.match(sent.id, /^msg-/);
    assert.equal(sent.reference, `${mainTingId}.${sent.id}`);

    // Bob replies using bare message ID (client qualifies it)
    const reply = await tBob.messages.reply({
      reply_to: sent.id,
      tldr: "Looks good",
      body: "Approved with minor nits",
    });
    assert.equal(reply.thread_id, sent.id);
    assert.equal(reply.reply_to, sent.reference);

    // messages.list & messages.get
    const listed = await tAlice.messages.list({ thread: sent.id, bodies: true });
    assert.equal(listed.items.length, 2);
    assert.equal(listed.items[0]?.id, sent.id);
    assert.equal(listed.items[1]?.id, reply.id);
    assert.equal(listed.items[0]?.body, "Full review notes here");

    const detail = await tAlice.messages.get(reply.id);
    assert.equal(detail.id, reply.id);
    assert.equal(detail.body, "Approved with minor nits");
    assert.equal(detail.sender, bobActorId);

    // Bob polls feed and inspects delivery views
    const polled = await bob.feed.poll({ ting: mainTingId });
    assert.ok(polled !== null);
    assert.ok(polled.events.some((e) => e.id === sent.id));

    const deliveryOrd = polled.events.find((e) => e.id === sent.id)!.ordinal;
    const feedList = await bob.feed.list({ ting: mainTingId });
    assert.ok(feedList.items.some((e) => e.ordinal === deliveryOrd));

    const delivery = await bob.feed.get(deliveryOrd);
    assert.equal(delivery.id, sent.id);
    assert.equal(delivery.body, "Full review notes here");
    assert.equal(delivery.direct, false);
    assert.ok(delivery.subscriptions.length >= 1);

    const subView = await bob.feed.get(deliveryOrd, { view: "subscriptions" });
    assert.equal(subView.direct, false);
    assert.ok(subView.subscriptions.length >= 1);

    const refView = await bob.feed.get(deliveryOrd, { view: "reference" });
    assert.equal(refView.reference, sent.reference);

    // Unsubscribe
    const removed = await tBob.subscriptions.remove(sub.id);
    assert.equal(removed.unsubscribed, true);
    assert.equal(removed.id, sub.id);
  });

  it("workflows (create, start, list, get, claim, update)", async () => {
    const tAlice = alice.in(mainTingId);
    const tBob = bob.in(mainTingId);

    const created = await tAlice.workflows.create({
      target: "/docs/task-a.md",
      content: "# Task A\n",
      description: "Write spec",
    });
    assert.match(created.id, /^wf-/);
    assert.equal(created.state, "pending");
    assert.equal(created.assignee, null);

    const started = await tAlice.workflows.start({
      target: "/docs/guide.md",
      description: "Review guide",
      assign: bobActorId,
    });
    assert.equal(started.state, "pending");
    assert.equal(started.assignee, bobActorId);

    const listed = await tAlice.workflows.list({ glob: "/docs/**" });
    assert.ok(listed.items.some((w) => w.id === created.id));
    assert.ok(listed.items.some((w) => w.id === started.id));

    const shown = await tAlice.workflows.get(created.id);
    assert.equal(shown.id, created.id);
    assert.equal(shown.description, "Write spec");

    const claimed = await tBob.workflows.claim(created.id);
    assert.equal(claimed.assignee, bobActorId);
    assert.equal(claimed.state, "in-progress");

    const completed = await tBob.workflows.update(created.id, {
      state: "in-progress:completed",
      description: "Spec finished",
    });
    assert.equal(completed.state, "completed");
    assert.equal(completed.description, "Spec finished");
  });

  it("structure (get, validate, create with dry_run and commit)", async () => {
    const t = alice.in(mainTingId);

    // Absent before defining /.config/structure/root.yaml
    const absent = await t.structure.get();
    assert.equal(absent.structure, "absent");

    const valAbsent = await t.structure.validate();
    assert.equal(valAbsent.structure, "absent");

    // Define a minimal valid structure + template
    const patternsYaml = "slug: '[a-z0-9]+(-[a-z0-9]+)*'\n";

    const rootYaml = [
      "$purpose: Root workspace",
      "$additional: true",
      "reports/:",
      "  $purpose: Status reports",
      '  "{slug}.md": {$use: report}',
    ].join("\n");

    const reportYaml = [
      "$kind: file",
      "$purpose: Weekly status report",
      "$format: markdown",
    ].join("\n");

    const templateYaml = [
      "description: Standard weekly report",
      "default: true",
      "parameters:",
      "  title:",
      "    description: Report title",
      "    type: string",
      "    required: true",
      "    example: Week 1",
    ].join("\n");

    const templateBody = "# {{title}}\n\nSummary.\n";

    await t.exec({
      script: [
        "mkdir -p /.config/structure/templates/report/standard",
        `cat <<'EOF' > /.config/structure/patterns.yaml\n${patternsYaml}EOF`,
        `cat <<'EOF' > /.config/structure/root.yaml\n${rootYaml}\nEOF`,
        `cat <<'EOF' > /.config/structure/report.yaml\n${reportYaml}\nEOF`,
        `cat <<'EOF' > /.config/structure/templates/report/standard/template.yaml\n${templateYaml}\nEOF`,
        `cat <<'EOF' > /.config/structure/templates/report/standard/content.md\n${templateBody}EOF`,
        "mkdir -p /reports",
      ].join("\n"),
      message: "Add structure definitions",
    });

    const catalog = await t.structure.get();
    assert.equal(catalog.structure, "catalog");
    assert.ok(catalog.types.some((ty) => ty.name === "report"));

    const typeDetail = await t.structure.get({ type: "report" });
    assert.equal(typeDetail.structure, "detail");

    const pathDetail = await t.structure.get("/reports/weekly.md");
    assert.equal(pathDetail.structure, "detail");

    const tplDetail = await t.structure.get({ template: "report/standard" });
    assert.equal(tplDetail.structure, "template");
    assert.equal(tplDetail.name, "standard");
    assert.equal(tplDetail.type, "report");

    const valid = await t.structure.validate();
    assert.equal(valid.structure, "validate");
    if (valid.structure === "validate") {
      assert.equal(valid.valid, true);
    }

    const dry = await t.structure.create({
      name: "report",
      target: "/reports/w1.md",
      dry_run: true,
      parameters: { title: "Week 1" },
    });
    assert.equal(dry.dry_run, true);
    assert.equal(dry.path, "/reports/w1.md");

    const created = await t.structure.create({
      name: "report",
      target: "/reports/w1.md",
      parameters: { title: "Week 1" },
    });
    assert.equal(created.dry_run, false);
    assert.ok(created.commit);

    const fileContent = await t.exec({ script: "cat /reports/w1.md", read_only: true });
    assert.match(fileContent.stdout, /# Week 1/);
  });

  it("ting.query returns properly typed rows for every query type", async () => {
    const tingsQ = await alice.query({ type: "tings" });
    assert.ok(tingsQ.items.some((row) => row.id === mainTingId && typeof row.title === "string"));

    const actorsQ = await alice.query({ type: "actors", ting: mainTingId });
    assert.ok(actorsQ.items.some((row) => row.actor_id === aliceActorId));

    const resourceQ = await alice.query({
      type: "resource",
      ting: mainTingId,
      path: "/docs/guide.md",
      include: ["content", "workflow"],
    });
    assert.equal(resourceQ.items.length, 1);
    assert.equal(resourceQ.items[0]?.path, "/docs/guide.md");
    assert.equal(resourceQ.items[0]?.content, "hello version one\n");

    const resourcesQ = await alice.query({
      type: "resources",
      ting: mainTingId,
      path: "/docs/*",
    });
    assert.ok(resourcesQ.items.some((r) => r.path === "/docs/guide.md"));

    const workflowsQ = await alice.query({
      type: "workflows",
      ting: mainTingId,
      all: true,
    });
    assert.ok(workflowsQ.items.length >= 2);

    const searchQ = await alice.query({
      type: "search",
      ting: mainTingId,
      text: "Week",
    });
    assert.ok(searchQ.items.some((h) => h.path === "/reports/w1.md"));

    const messagesQ = await alice.query({
      type: "messages",
      ting: mainTingId,
    });
    assert.ok(messagesQ.items.length >= 2);
    assert.equal(typeof messagesQ.through, "number");

    const eventsQ = await alice.query({
      type: "events",
      ting: mainTingId,
    });
    assert.ok(eventsQ.items.length >= 2);

    const historyQ = await alice.query({
      type: "history",
      ting: mainTingId,
    });
    assert.ok(historyQ.items.length >= 1);
    assert.equal(typeof historyQ.items[0]?.version, "number");

    const feedQ = await bob.query({
      type: "feed",
      ting: mainTingId,
    });
    assert.ok(feedQ.items.length >= 1);
    assert.equal(typeof feedQ.items[0]?.ordinal, "number");
  });

  it("ting.connection.hold acquires, renews, refuses a second holder, and releases", async () => {
    const lease = await alice.connection.hold({
      renewIntervalMs: 150,
    });
    try {
      assert.equal(lease.active, true);
      assert.equal(lease.status.connected, true);
      assert.ok(lease.lease.length > 0);

      // Verify actor shows connected.
      const status = await alice.me.get();
      assert.equal(status.connected, true);

      // Second holder for the same actor is refused with 409 conflict.
      await assert.rejects(
        () => alice.connection.hold(),
        (err: unknown) => err instanceof TingError && err.status === 409 && err.code === "conflict",
      );

      // Wait long enough for at least one renewal cycle to succeed cleanly.
      await new Promise((r) => setTimeout(r, 350));
      assert.equal(lease.active, true);
    } finally {
      await lease.release();
    }

    assert.equal(lease.active, false);
    // Second release is a safe no-op.
    await lease.release();

    const afterRelease = await alice.me.get();
    assert.equal(afterRelease.connected, false);
  });

  it("ting.connection.hold fires onLost on stale lease and TTL expiry, and allows retrying release", async () => {
    // 1) Stale lease on renewal -> active becomes false and onLost fires with 409.
    const lostErrors: TingError[] = [];
    const lease1 = await alice.connection.hold({
      renewIntervalMs: 60,
      onLost: (err) => lostErrors.push(err),
    });
    try {
      // Externally release the lease so the next renewal receives 409 stale_lease.
      await alice.request({
        method: "DELETE",
        path: "/connection",
        headers: { "x-ting-lease": lease1.lease },
      });

      const deadline = Date.now() + 2000;
      while (lease1.active && Date.now() < deadline) {
        await new Promise((r) => setTimeout(r, 25));
      }
      assert.equal(lease1.active, false);
      assert.equal(lostErrors.length, 1);
      assert.equal(lostErrors[0]?.status, 409);
      assert.equal(lostErrors[0]?.code, "stale_lease");
    } finally {
      await lease1.release();
    }

    // 2) Unreachable server past the 45s server lease TTL -> active becomes false and onLost fires.
    let dropRenew = false;
    let failFirstRelease = false;
    let renewCount = 0;
    const flakyKeys = generateKeys();
    const flakyAlice = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:lease-flaky",
        keys: flakyKeys,
        fetch: async (input, init) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
          if (url.endsWith("/v1/connection/renew")) {
            renewCount += 1;
            if (dropRenew) {
              throw new TypeError("Simulated offline daemon");
            }
          }
          if (failFirstRelease && init?.method === "DELETE" && url.endsWith("/v1/connection")) {
            failFirstRelease = false;
            throw new TypeError("Simulated failed release");
          }
          return globalThis.fetch(input, init);
        },
      }),
      retries: 0,
      retryDelayMs: 5,
    });
    await flakyAlice.me.update({ name: "Lease Flaky" });

    const realDateNow = Date.now;
    let clockOffsetMs = 0;
    Date.now = () => realDateNow() + clockOffsetMs;
    let lease2;
    try {
      const expiryErrors: TingError[] = [];
      lease2 = await flakyAlice.connection.hold({
        renewIntervalMs: 30,
        onLost: (err) => expiryErrors.push(err),
      });
      dropRenew = true;
      clockOffsetMs = 46_000;
      const expiryDeadline = realDateNow() + 2000;
      while (lease2.active && realDateNow() < expiryDeadline) {
        await new Promise((r) => setTimeout(r, 20));
      }
      assert.equal(lease2.active, false);
      assert.equal(expiryErrors.length, 1);
      assert.equal(expiryErrors[0]?.code, "network");
    } finally {
      Date.now = realDateNow;
    }

    // 3) Failed release() stops background renewals immediately, and can still be retried.
    dropRenew = false;
    await flakyAlice.request({
      method: "DELETE",
      path: "/connection",
      headers: { "x-ting-lease": lease2.lease },
    });
    const lease3 = await flakyAlice.connection.hold({ renewIntervalMs: 30 });
    failFirstRelease = true;
    await assert.rejects(
      () => lease3.release(),
      (err: unknown) => err instanceof TingError && err.code === "network",
    );
    const renewsAfterFailedRelease = renewCount;
    await new Promise((r) => setTimeout(r, 100));
    assert.equal(
      renewCount,
      renewsAfterFailedRelease,
      "Background renewals must stop once release() is requested",
    );
    assert.equal(lease3.active, true, "Lease remains active if release failed");
    await lease3.release();
    assert.equal(lease3.active, false);
    const finalStatus = await flakyAlice.me.get();
    assert.equal(finalStatus.connected, false);
  });

  it("ting.restrict issues a scoped token and ting.request reaches unmapped routes", async () => {
    const restricted = await alice.restrict({
      identity: "test:scoped",
      tings: [mainTingId],
      actions: ["resource.read"],
    });
    assert.ok(restricted.token.startsWith("ting_"));

    const scopedKeys = generateKeys();
    const scopedClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token: restricted.token,
        identity: "test:scoped",
        keys: scopedKeys,
      }),
    });

    // Can read catalog for allowed ting
    const ting = await scopedClient.tings.get(mainTingId);
    assert.equal(ting.id, mainTingId);

    // Cannot create tings (manage.tings is false)
    await assert.rejects(
      () => scopedClient.tings.create({ title: "Denied" }),
      (err: unknown) => err instanceof TingError && err.status === 403 && err.code === "forbidden",
    );

    // ting.request reaches /v1/skills without a dedicated method
    const skills = await alice.request<{ topics?: unknown[] }>({
      method: "GET",
      path: "/skills",
    });
    assert.ok(skills !== null && typeof skills === "object");
  });

  it("publishes an actor and exchanges a command and result through ordinary messages", async () => {
    await bob.me.joinAll();
    await bob.me.declare([{ name: "sync", doc: "Import issues" }]);
    await bob.services.publish("github");
    const directory = await alice.services.list({ ting: mainTingId });
    assert.equal(directory.items[0]?.id, bobActorId);
    assert.equal((await alice.actors.get("github")).commands[0]?.name, "sync");
    const command = { name: "sync", args: {} };
    const sent = await alice.in(mainTingId).messages.send({
      to: ["github"], tldr: "/github sync", command,
    });
    assert.deepEqual((await bob.in(mainTingId).messages.get(sent.id)).command, command);
    const reply = await bob.in(mainTingId).messages.reply({
      reply_to: sent.id, tldr: "Synchronized", result: { updated: 3 },
    });
    assert.deepEqual((await alice.in(mainTingId).messages.get(reply.id)).result, { updated: 3 });
    await bob.services.unpublish("github");
    assert.equal((await alice.services.list()).items.length, 0);
    await bob.me.declare([]);
  });

  it("me.close permanently closes an identity and rejects later calls with 410", async () => {
    const temp = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:closing",
        keys: generateKeys(),
      }),
    });
    const created = await temp.me.update({ name: "Temporary" });
    const closed = await temp.me.close({ reason: "Test complete" });
    assert.equal(closed.actor_id, created.actor_id);
    assert.equal(closed.reason, "Test complete");

    await assert.rejects(
      () => temp.me.get(),
      (err: unknown) =>
        err instanceof TingError && err.status === 410 && err.code === "identity_closed",
    );
  });

  it("exposes message notified/warnings, owner rule delivery, DM membership, workflow event fields, and no_identity", async () => {
    const warnings: string[] = [];
    const sender = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:pr7-sender",
        keys: generateKeys(),
      }),
      onWarning: (w) => warnings.push(w),
    });
    const receiver = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:pr7-receiver",
        keys: generateKeys(),
      }),
    });

    const senderMe = await sender.me.update({ name: "PR7 Sender" });
    const receiverMe = await receiver.me.update({ name: "PR7 Receiver" });

    // Create a dedicated ting with a slug so we can also test deprecated slug warnings.
    const ting = await sender.tings.create({ title: "PR7 Ergonomics", slug: "pr7-old-slug" });
    await sender.in(ting.id).join();
    await receiver.in(ting.id).join();

    // Receiver owns /owned.md and has never connected and has no subscriptions.
    await receiver.in(ting.id).files.put("/owned.md", "# Owned\n");

    // 1. DM to a joined actor that has never connected succeeds, returns notified, and warns unconnected sender.
    const dm = await sender.in(ting.id).messages.send({
      to: [receiverMe.actor_id],
      tldr: "DM to never-connected member",
    });
    assert.equal(dm.notified.count, 1);
    assert.deepEqual(dm.notified.actors, [{ id: receiverMe.actor_id, name: "PR7 Receiver" }]);
    assert.ok(
      warnings.some((w) => w.includes("not connected")),
      `Expected unconnected warning, got: ${JSON.stringify(warnings)}`,
    );

    // 2. Resource message delivers to owner without a subscription, with rule: "owner" & because.
    const resMsg = await sender.in(ting.id).messages.send({
      to: ["/owned.md"],
      tldr: "Comment on owned resource",
    });
    assert.equal(resMsg.notified.count, 1);
    assert.deepEqual(resMsg.notified.actors, [{ id: receiverMe.actor_id, name: "PR7 Receiver" }]);

    const polled = await receiver.feed.poll({ after: 0, ting: ting.id, wait: 2 });
    let ownerItem = polled?.events.find((e) => e.id === resMsg.id);
    if (!ownerItem) {
      const feed = await receiver.feed.list({ ting: ting.id });
      ownerItem = feed.items.find((e) => e.id === resMsg.id);
    }
    assert.ok(ownerItem, "Owner must receive message on owned resource");
    assert.equal(ownerItem.rule, "owner");
    assert.ok(ownerItem.because?.includes("/owned.md"));

    const delivery = await receiver.feed.get(ownerItem.ordinal);
    assert.equal(delivery.direct, false);
    assert.ok(
      delivery.subscriptions.some(
        (s) => s.id === "system" && "rule" in s && s.rule === "owner" && s.because.includes("/owned.md"),
      ),
    );

    // 3. Workflow events carry assignee & description, and actor's own workflow events do not wake its feed.
    const senderFeedBefore = await sender.feed.list({ ting: ting.id });
    const wf = await sender.in(ting.id).workflows.start({
      target: "/owned.md",
      assign: senderMe.actor_id,
      description: "Verify PR7 workflow fields",
    });
    const events = await sender.query({ type: "events", ting: ting.id });
    const wfEvent = events.items.find((e) => e.type.startsWith("workflow.") && e.workflow?.id === wf.id);
    assert.ok(wfEvent?.workflow, "Expected workflow event with workflow ref");
    assert.equal(wfEvent.workflow.state, wf.state);
    assert.equal(wfEvent.workflow.assignee, senderMe.actor_id);
    assert.equal(wfEvent.workflow.description, "Verify PR7 workflow fields");

    const senderFeedAfter = await sender.feed.list({ ting: ting.id });
    assert.equal(
      senderFeedAfter.items.length,
      senderFeedBefore.items.length,
      "Actor's own workflow event must not be routed to its own feed",
    );

    // 4. Deprecated slug warning also flows through onWarning.
    await sender.tings.update(ting.id, { slug: "pr7-new-slug" });
    warnings.length = 0;
    await sender.tings.get("pr7-old-slug");
    assert.ok(
      warnings.some((w) => w.includes("pr7-new-slug")),
      `Expected deprecated slug warning, got: ${JSON.stringify(warnings)}`,
    );

    // 5. Leaving ends DM eligibility (422 invalid_input).
    await receiver.in(ting.id).leave();
    await assert.rejects(
      () => sender.in(ting.id).messages.send({ to: [receiverMe.actor_id], tldr: "After leave" }),
      (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
    );

    // 6. Joining or connecting without an identity fails with 404 no_identity.
    const anon = createClient({
      transport: relayTransport({
        url: daemon.url,
        headers: { authorization: `Bearer ${token}` },
      }),
      retries: 0,
    });
    await assert.rejects(
      () => anon.in(ting.id).join(),
      (err: unknown) => err instanceof TingError && err.status === 404 && err.code === "no_identity",
    );
    await assert.rejects(
      () => anon.connection.hold(),
      (err: unknown) => err instanceof TingError && err.status === 404 && err.code === "no_identity",
    );

    await Promise.all([sender.close(), receiver.close(), anon.close()]);
  });
});
