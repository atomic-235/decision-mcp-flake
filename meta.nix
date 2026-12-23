{ lib }:
{
  description = "MCP 2026-07-28 decision-model server with Playwright-driven browsing";
  homepage = "https://github.com/atomic-235/decision-mcp-flake";
  license = lib.licenses.mit;
  platforms = [ "x86_64-linux" ];
  mainProgram = "decision-mcp";
}
