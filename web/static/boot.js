// Load the official @trimjs/web-app SDK (vendored ESM, version 0.7.0) before the app.
// In a regular browser the SDK has no host to talk to; all calls degrade gracefully.
import { TrimApp } from "./vendor/trim-web-app.js";

window.TrimApp = TrimApp;
await import("./app.js");
