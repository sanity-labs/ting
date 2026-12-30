# ting-app

Headless building blocks for real-time web apps on [Ting](../../README.md), built on
[ting-core](../ting-core/README.md). Everything is plain TypeScript: state to
subscribe to and actions to call. There is no markup, styling or UI framework.

This first version has passkey login, sessions and the relay that connects a browser
to ting as the logged-in person.

> **Anyone who can reach the site can sign up and act in every ting the server's
> token can reach.** Run it only on a network that already controls who gets in.

## Server

```ts
import { createServer } from "node:http";
import { createTingApp } from "ting-app/server";

const app = createTingApp({
  name: "Navigator",
  origin: "https://navigator.example.com", // exactly what people open
  tingUrl: "http://127.0.0.1:7744",
  token: process.env.TING_TOKEN,           // a regular user token
  secret: process.env.APP_SECRET,          // 32 or more random characters
  database: "./app.sqlite",
});

const server = createServer(async (req, res) => {
  if (await app.request(req, res)) return;
  // Your own pages. app.user(req) is the logged-in person or null.
});
server.on("upgrade", (req, socket, head) => {
  if (!app.upgrade(req, socket, head)) socket.destroy();
});
```

`app.handle(request)` does the same for servers that use standard `Request` objects.
WebSockets still need `upgrade`. Needs Node 22.13 or later. Run one process per database.

- **Choose the hostname before inviting people.** Passkeys stop working if it changes.
  It must use HTTPS, except on `localhost`.
- **Back up the database and the secret together.** They hold everyone's ting keys, and
  ting cannot replace a lost key.
- Removing a passkey logs the person out everywhere else.
- Someone who loses all their passkeys cannot get back in. Encourage a second one.

## Browser

```ts
import { createAuth } from "ting-app";

const auth = createAuth();

auth.subscribe((state) => {
  if (state.status === "signed-in") {
    state.user;   // { id, name, actor }
    state.client; // a ting-core client acting as this person
  }
});

await auth.register({ name: "Ada" }); // a passkey, an account and a ting actor
await auth.logout();
await auth.login();
await auth.addPasskey();              // for another device
```

| `state.status` | Meaning |
| --- | --- |
| `loading` | Asking the server who is logged in |
| `signed-out` | Show login |
| `signed-in` | `user` and `client` are available |
| `unavailable` | The app server did not answer. Call `auth.refresh()` to try again |

The client closes when its session ends, so make new live views from the new
`state.client`. Other tabs follow a logout or a change of user as soon as they use
the client or have a live view open.

Call `register`, `login` and `addPasskey` from a click. Failures are `TingError`s:

| `code` | Meaning |
| --- | --- |
| `passkey_canceled` | The person canceled, waited too long or had no passkey. Browsers do not say which |
| `passkey_exists` | This device already has a passkey for the account |
| `enrollment_failed` | The passkey is saved but ting was down. Logging in finishes the signup |
| `network` | The app server cannot be reached |

People show as connected in ting while they have a live view open in any tab.

## Limits

- The relay covers ting's normal routes. Admin and token routes, closing an identity and
  `client.connection` are not available in the browser.
- File responses are held in memory by the server, so ranges and streaming of large
  files are not supported yet.
- The package is private and unpublished.

## Tests

`pnpm test` needs a built `tingd` (or `TINGD_BIN`) and Chrome (or `CHROME_BIN`).
