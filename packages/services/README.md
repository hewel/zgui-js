# `@hewel/zgui-services`

Capability-gated native host service APIs for `zgui-js` applications.

## Install

```sh
bun add @hewel/zgui-services
```

The package compiles to strict ES2022 `.js` and `.d.ts` modules with zero browser or Node globals and supports `exactOptionalPropertyTypes` and `skipLibCheck: false` under both `tsrs` and `tsc`.

## Core request contract

Never invoke host services at module top level. Call them during mount, reactive effects, or event handlers and release handles on cleanup.

```ts
import { readTextAsset } from "@hewel/zgui-services";

const request = readTextAsset("assets/message.txt");
request.promise.then(
  text => console.log(text),
  error => console.error(error),
);
request.cancel();
```

- `HostRequest<T>` exposes a readonly `promise` and an idempotent synchronous `cancel()`. Cancelling a pending request rejects `promise` with a `HostServiceError` whose `code` is `"Cancelled"`.
- `HostServiceError` extends `Error` with a readonly string `code`. Branch on `error.code`, not `error.message`.
- Owner-scoped helpers (`loadTextAsset`, `loadImageAsset`, `loadImageBytes`, `loadImagePixels`, `loadSystemImage`, `createKvState`, `createHostQuery`, and subscription functions) clean up automatically inside a Solid owner. Release handles explicitly when called outside an owner.

## Service families

All host I/O requires explicit `zgui.capabilities` declarations in `package.json` sealed into `manifest.json`. Undeclared calls fail with `E_CAPABILITY`.

| Family                       | Exports                                                                                                                                                                                                                                                                                                                                                                                                            |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Capabilities and endpoints   | `getResolvedCapabilities`, `getAuthorizedEndpoint`, `getAuthorizedImagePrefix`                                                                                                                                                                                                                                                                                                                                     |
| Package assets and images    | `readTextAsset`, `loadTextAsset`, `registerImageAsset`, `loadImageAsset`, `registerImageBytes`, `loadImageBytes`, `registerImagePixels`, `loadImagePixels`                                                                                                                                                                                                                                                         |
| Offscreen capture and fonts  | `captureNodePng`, `listFontFamilies`                                                                                                                                                                                                                                                                                                                                                                               |
| Unix sockets and streams     | `connectUnixSocket`, `connectTypedUnixSocket`, `createUnixSocketRpc`, `acceptFrameStreams`, `onFrameStream`, `FrameStreamHandle`, `acceptRawImages`, `onRawImage`, `RawImageDelivery`, `UnixSocket.sendDescriptorHandoff`                                                                                                                                                                                          |
| Commands and control         | `spawnCommand`, `onControlMessage`                                                                                                                                                                                                                                                                                                                                                                                 |
| Activation                   | `getInitialActivation`, `onActivation`, `ActivationInfo`                                                                                                                                                                                                                                                                                                                                                           |
| Clipboard                    | `readClipboardText`, `clipboardReadText`, `writeClipboardText`, `readClipboardImage`, `clipboardReadImage`, `writeClipboardImage`, `readClipboardSystemEntries`, `clipboardReadSystemEntries`, `writeClipboardSystemEntries`                                                                                                                                                                                       |
| SQLite and KV                | `openDatabase`, `openKvStore`, `createKvState`                                                                                                                                                                                                                                                                                                                                                                     |
| Workspace files and grants   | `openFileDialog`, `saveFileDialog`, `openDirectoryDialog`, `openAuthorizedDirectory`, `watchDirectory`, `persistHandle`, `restoreBookmark`, `listBookmarks`, `revokeBookmark`, `listGrants`, `revokeGrant`, `clearGrants`                                                                                                                                                                                          |
| System files                 | `openSystemDirectory`, `openSystemDirectoryDialog`, `openDroppedSystemDirectory`, `persistSystemGrant`, `restoreSystemGrant`, `readSystemFileText`, `readSystemFileBytes`, `registerSystemImage`, `loadSystemImage`, `startFileJob`, `startRenameJob`, `listTrash`, `listVolumes`, `watchVolumes`, `watchSystemDirectory`, `loadCachedThumbnail`, `saveCachedThumbnail`, `openExternal`, `startOutboundSystemDrag` |
| Network                      | `httpRequest`, `openEventStream`, `connectWebSocket`, `createScopedFetch`                                                                                                                                                                                                                                                                                                                                          |
| Time, locale, and collation  | `getSystemTimeZone`, `getSystemLocale`, `isValidTimeZone`, `toZonedDateTime`, `fromZonedDateTime`, `addZonedDuration`, `formatDateTime`, `getCalendarLabels`, `compareStrings`, `collatorSortIndices`                                                                                                                                                                                                              |
| Reactive queries and workers | `createHostQuery`, `spawnWorker`                                                                                                                                                                                                                                                                                                                                                                                   |

Read [Shell surfaces and host services specification](https://github.com/hewel/zgui-js/blob/main/docs/specs/shell-and-services.md) for capability schemas, byte limits, wire framing (`0x00` through `0x04`), descriptor handoff rules, and preview fixture contracts.

## License

Apache-2.0. See `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
