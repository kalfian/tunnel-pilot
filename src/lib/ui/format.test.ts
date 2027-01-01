import { describe, it, expect } from "vitest";
import {
  describeReverseRoute,
  directionKeywords,
  formatRoute,
  listenPort,
  type Route,
} from "./format";

const LOCAL: Route = {
  direction: "local",
  localBindAddress: "127.0.0.1",
  localPort: 5432,
  remoteHost: "10.0.4.12",
  remotePort: 5433,
};
const REVERSE: Route = {
  direction: "remote",
  localBindAddress: "127.0.0.1",
  localPort: 3000,
  remoteHost: "localhost",
  remotePort: 8080,
};

describe("route formatting", () => {
  it("reads listener → target in both directions", () => {
    expect(formatRoute(LOCAL)).toBe("127.0.0.1:5432 → 10.0.4.12:5433");
    expect(formatRoute(REVERSE)).toBe("localhost:8080 → 127.0.0.1:3000");
  });

  it("brackets IPv6 addresses of a reverse route", () => {
    expect(formatRoute({ ...REVERSE, remoteHost: "::1" })).toBe(
      "[::1]:8080 → 127.0.0.1:3000",
    );
  });

  it("gives the port clients connect to", () => {
    expect(listenPort(LOCAL)).toBe(5432);
    expect(listenPort(REVERSE)).toBe(8080);
  });

  it("puts a reverse route in words", () => {
    expect(describeReverseRoute(REVERSE)).toBe(
      "Reverse tunnel: the SSH server listens on localhost:8080 and delivers to 127.0.0.1:3000",
    );
  });

  it("adds search words for reverse tunnels only", () => {
    expect(directionKeywords(REVERSE)).toBe("reverse remote");
    expect(directionKeywords(LOCAL)).toBe("");
  });
});
