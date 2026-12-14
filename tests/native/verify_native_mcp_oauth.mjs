import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { generateKeyPairSync, randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { request as forward } from "node:http";
import { createServer } from "node:https";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import path from "node:path";
import { getCACertificates, setDefaultCACertificates } from "node:tls";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const version = "2026-07-28";
const scope = "mcp:access";
const otherScope = "fixture:other";
const redirectUri = "http://127.0.0.1:18013/callback";
const clientId = "mcp-acceptance";
const introspectionId = "gateway";
const metadataPath = "/.well-known/oauth-protected-resource/mcp";
const rootMetadataPath = "/.well-known/oauth-protected-resource";

async function tlsFixture(workspace) {
  const openssl = (args) => promisify(execFile)("openssl", args, { cwd: workspace, timeout: 10_000 });
  await openssl(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
    "-subj", "/CN=DeepSeek OAuth acceptance CA", "-addext", "basicConstraints=critical,CA:TRUE",
    "-addext", "keyUsage=critical,keyCertSign,cRLSign",
    "-keyout", "ca-key.pem", "-out", "ca.pem"]);
  await openssl(["req", "-new", "-newkey", "rsa:2048", "-nodes",
    "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
    "-addext", "basicConstraints=critical,CA:FALSE",
    "-addext", "keyUsage=critical,digitalSignature,keyEncipherment",
    "-addext", "extendedKeyUsage=serverAuth",
    "-keyout", "key.pem", "-out", "leaf.csr"]);
  await openssl(["x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca-key.pem",
    "-CAcreateserial", "-copy_extensions", "copy", "-days", "1", "-out", "cert.pem"]);
  await openssl(["verify", "-x509_strict", "-purpose", "sslserver", "-verify_ip", "127.0.0.1",
    "-CAfile", "ca.pem", "cert.pem"]);
  const caFile = path.join(workspace, "ca.pem");
  const [key, cert, ca] = await Promise.all([
    readFile(path.join(workspace, "key.pem")), readFile(path.join(workspace, "cert.pem")), readFile(caFile, "utf8"),
  ]);
  return { caFile, ca, tls: { key, cert } };
}

async function listen(server) {
  const ready = once(server, "listening");
  server.listen(0, "127.0.0.1");
  await ready;
  return `https://127.0.0.1:${server.address().port}`;
}

// Scripted sign-in and consent for the disposable accounts. The issuer still
// creates the authorization code, checks PKCE and issues the resource-bound token.
// https://github.com/panva/node-oidc-provider/blob/v9.16.1/lib/actions/interaction.js
async function completeInteraction(provider, req, res) {
  const { prompt, params, session, grantId } = await provider.interactionDetails(req, res);
  assert.equal(params.client_id, clientId);
  if (prompt.name === "login") {
    await provider.interactionFinished(req, res, { login: { accountId: "local-acceptance" } },
      { mergeWithLastSubmission: false });
    return;
  }
  assert.equal(prompt.name, "consent");
  const grant = grantId ? await provider.Grant.find(grantId)
    : new provider.Grant({ accountId: session.accountId, clientId });
  for (const [resource, scopes] of Object.entries(prompt.details.missingResourceScopes ?? {})) {
    grant.addResourceScope(resource, scopes.join(" "));
  }
  await provider.interactionFinished(req, res, { consent: { grantId: await grant.save() } },
    { mergeWithLastSubmission: true });
}

async function authorizeThroughRedirects(url, issuer) {
  const cookies = new Map();
  for (let hop = 0; hop < 12; hop++) {
    assert.equal(url.origin, issuer);
    const response = await fetch(url, {
      headers: { cookie: [...cookies.values()].join("; ") },
      redirect: "manual",
      signal: AbortSignal.timeout(5000),
    });
    await response.body?.cancel();
    for (const value of response.headers.getSetCookie()) {
      const raw = value.split(";", 1)[0];
      cookies.set(raw.slice(0, raw.indexOf("=")), raw);
    }
    assert.ok([302, 303].includes(response.status), `OAuth redirect returned HTTP ${response.status}`);
    url = new URL(response.headers.get("location"), issuer);
    if (`${url.origin}${url.pathname}` === redirectUri) return url.searchParams;
  }
  throw new Error("The issuer did not finish the authorization redirect");
}

export async function startOAuthFixture(modules, origin) {
  assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/u);
  const require = createRequire(path.join(modules, "package.json"));
  const { Client, StreamableHTTPClientTransport, UnauthorizedError, IssuerMismatchError } =
    require("@modelcontextprotocol/client");
  const { Provider } = await import(pathToFileURL(require.resolve("oidc-provider")).href);
  const packageVersion = (name) => require(path.join(modules, "node_modules", name, "package.json")).version;
  const workspace = await mkdtemp(path.join(tmpdir(), "deepseek-mcp-oauth-"));
  const previousCAs = getCACertificates("default");
  const servers = [];
  const close = async () => {
    for (const server of servers) {
      server.close();
      server.closeAllConnections();
    }
    setDefaultCACertificates(previousCAs);
    await rm(workspace, { recursive: true, force: true });
  };

  try {
    const { caFile, ca, tls } = await tlsFixture(workspace);
    setDefaultCACertificates([...previousCAs, ca]);
    const proxy = createServer(tls, (req, res) => {
      if (!["/mcp", metadataPath, rootMetadataPath].includes(req.url)) {
        res.writeHead(404).end();
        return;
      }
      const upstream = forward(origin + req.url, { method: req.method, headers: req.headers }, (reply) => {
        res.writeHead(reply.statusCode, reply.headers);
        reply.pipe(res);
      });
      upstream.on("error", () => res.destroy());
      res.on("close", () => upstream.destroy());
      req.pipe(upstream);
    });
    const issuerServer = createServer(tls);
    issuerServer.on("tlsClientError", (error) => console.error("OAuth issuer TLS error", error.code));
    servers.push(proxy, issuerServer);
    const [publicOrigin, issuer] = await Promise.all(servers.map(listen));
    const resource = `${publicOrigin}/mcp`;
    const otherResource = `${publicOrigin}/other`;
    const secret = randomBytes(32).toString("hex");
    const signingKey = generateKeyPairSync("rsa", { modulusLength: 2048 }).privateKey.export({ format: "jwk" });
    const provider = new Provider(issuer, {
      clients: [{
        client_id: clientId, redirect_uris: [redirectUri], token_endpoint_auth_method: "none",
        application_type: "native",
      }, {
        client_id: introspectionId, client_secret: secret, grant_types: ["client_credentials"],
        response_types: [], redirect_uris: [], token_endpoint_auth_method: "client_secret_basic",
      }],
      cookies: { keys: [randomBytes(32).toString("hex")] },
      jwks: { keys: [signingKey] },
      findAccount: (_ctx, id) => id === "local-acceptance"
        ? { accountId: id, claims: () => ({ sub: id }) } : undefined,
      features: {
        devInteractions: { enabled: false },
        introspection: { enabled: true, allowedPolicy: (_ctx, client) => client.clientId === introspectionId },
        clientCredentials: { enabled: true },
        resourceIndicators: {
          enabled: true,
          getResourceServerInfo: (_ctx, indicator) => {
            assert.ok([resource, otherResource].includes(indicator));
            return { scope: `${scope} ${otherScope}`, audience: indicator, accessTokenFormat: "opaque" };
          },
        },
      },
    });
    provider.on("introspection.error", (_ctx, error) => console.error("OAuth issuer introspection error", error.error));
    const handler = provider.callback();
    let introspectionPath = "";
    let introspectionCalls = 0;
    issuerServer.on("request", (req, res) => {
      if (introspectionPath && req.url.split("?", 1)[0] === introspectionPath) {
        introspectionCalls += 1;
      }
      if (req.url.startsWith("/interaction/")) {
        completeInteraction(provider, req, res).catch(() => res.writeHead(500).end());
      } else {
        handler(req, res);
      }
    });
    const metadataResponse = await fetch(`${issuer}/.well-known/openid-configuration`, {
      signal: AbortSignal.timeout(5000),
    });
    assert.equal(metadataResponse.status, 200);
    const metadata = await metadataResponse.json();
    introspectionPath = new URL(metadata.introspection_endpoint).pathname;
    assert.equal(metadata.issuer, issuer);
    assert.equal(metadata.authorization_response_iss_parameter_supported, true);
    const basic = `Basic ${Buffer.from(`${introspectionId}:${secret}`).toString("base64")}`;

    async function unsuitableToken(audience, scope) {
      const response = await fetch(metadata.token_endpoint, {
        method: "POST", headers: { authorization: basic },
        body: new URLSearchParams({ grant_type: "client_credentials", resource: audience, scope }),
        signal: AbortSignal.timeout(5000),
      });
      assert.equal(response.status, 200, "The issuer did not issue the negative control token");
      const { access_token } = await response.json();
      assert.ok(access_token);
      return access_token;
    }

    async function ping(token, headers = {}) {
      return fetch(resource, {
        method: "POST",
        headers: { ...headers, authorization: `Bearer ${token}`, "content-type": "application/json" },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "ping" }),
        signal: AbortSignal.timeout(5000),
      });
    }

    async function expectDenial(token, status, error) {
      const response = await ping(token);
      assert.equal(response.status, status);
      assert.equal((await response.json()).error, error);
    }

    return {
      env: {
        MCP_OAUTH_RESOURCE: resource,
        MCP_OAUTH_ISSUER: issuer,
        MCP_OAUTH_INTROSPECTION_URL: metadata.introspection_endpoint,
        MCP_OAUTH_CLIENT_ID: introspectionId,
        MCP_OAUTH_CLIENT_SECRET: secret,
        MCP_OAUTH_CA_FILE: caFile,
      },
      close,
      async connect(gatewayToken) {
        let redirect;
        let verifier;
        let discovery;
        let tokens;
        const state = randomUUID();
        // https://ts.sdk.modelcontextprotocol.io/v2/clients/oauth
        const authProvider = {
          redirectUrl: redirectUri,
          clientMetadata: { redirect_uris: [redirectUri], application_type: "native", token_endpoint_auth_method: "none" },
          clientInformation: (context) => context?.issuer === issuer ? { client_id: clientId } : undefined,
          tokens: () => tokens,
          saveTokens: (value) => { tokens = value; },
          state: () => state,
          redirectToAuthorization: (url) => { redirect = url; },
          saveCodeVerifier: (value) => { verifier = value; },
          codeVerifier: () => verifier,
          saveDiscoveryState: (value) => { discovery = value; },
          discoveryState: () => discovery,
        };
        const options = { authProvider };
        const client = new Client({ name: "deepseek-native-acceptance", version: "1.0.0" }, {
          versionNegotiation: { mode: { pin: version } },
          capabilities: { elicitation: { form: {} }, sampling: {} },
        });
        const pending = new StreamableHTTPClientTransport(new URL(resource), options);
        try {
          await assert.rejects(client.connect(pending), UnauthorizedError);
          assert.equal(redirect.searchParams.get("code_challenge_method"), "S256");
          assert.equal(redirect.searchParams.get("resource"), resource);
          const callback = await authorizeThroughRedirects(redirect, issuer);
          assert.equal(callback.get("state"), state);
          assert.equal(callback.get("iss"), issuer);
          assert.ok(callback.has("code"), "The issuer did not return an authorization code");
          const wrongIssuer = new URLSearchParams(callback);
          wrongIssuer.set("iss", otherResource);
          await assert.rejects(pending.finishAuth(wrongIssuer), IssuerMismatchError);
          await pending.finishAuth(callback);
          await client.connect(new StreamableHTTPClientTransport(new URL(resource), options));
          assert.equal(client.getServerVersion()?.name, "deepseek-infra");
          const [pathMetaRes, rootMetaRes] = await Promise.all([
            fetch(`${publicOrigin}${metadataPath}`, { signal: AbortSignal.timeout(5000) }),
            fetch(`${publicOrigin}${rootMetadataPath}`, { signal: AbortSignal.timeout(5000) }),
          ]);
          assert.equal(pathMetaRes.status, 200);
          assert.equal(rootMetaRes.status, 200);
          assert.match(pathMetaRes.headers.get("content-type") ?? "", /^application\/json/iu);
          assert.match(rootMetaRes.headers.get("content-type") ?? "", /^application\/json/iu);
          const [pathMeta, rootMeta] = await Promise.all([pathMetaRes.json(), rootMetaRes.json()]);
          assert.deepEqual(rootMeta, pathMeta);
          assert.equal(rootMeta.resource, resource);
          assert.deepEqual(rootMeta.authorization_servers, [issuer]);
          assert.ok(rootMeta.scopes_supported.includes(scope));

          const getMcp = await fetch(resource, {
            method: "GET",
            headers: { authorization: `Bearer ${tokens.access_token}` },
            signal: AbortSignal.timeout(5000),
          });
          assert.equal(getMcp.status, 405);
          assert.match(getMcp.headers.get("allow") ?? "", /\bPOST\b/u);
          assert.match(getMcp.headers.get("allow") ?? "", /\bDELETE\b/u);
          await getMcp.body?.cancel();

          const deleteMcp = await fetch(resource, {
            method: "DELETE",
            headers: { authorization: `Bearer ${tokens.access_token}` },
            signal: AbortSignal.timeout(5000),
          });
          assert.equal(deleteMcp.status, 204);
          await deleteMcp.body?.cancel();

          const introspectionsBefore = introspectionCalls;
          const cachedPing1 = await ping(tokens.access_token);
          assert.equal(cachedPing1.status, 200);
          await cachedPing1.body?.cancel();
          const cachedPing2 = await ping(tokens.access_token);
          assert.equal(cachedPing2.status, 200);
          await cachedPing2.body?.cancel();
          assert.equal(
            introspectionCalls,
            introspectionsBefore,
            "Cached OAuth token unexpectedly triggered extra introspection calls",
          );
          await expectDenial(gatewayToken, 401, "invalid_token");
          await expectDenial(await unsuitableToken(otherResource, scope), 401, "invalid_token");
          await expectDenial(await unsuitableToken(resource, otherScope), 403, "insufficient_scope");
          const foreignOrigin = await ping(tokens.access_token, { origin: issuer });
          assert.equal(foreignOrigin.status, 403);
          await foreignOrigin.body?.cancel();
          return {
            client, token: tokens.access_token,
            evidence: {
              protocolVersion: version,
              mcpSdkVersion: packageVersion("@modelcontextprotocol/client"),
              oauth: {
                issuer: "oidc-provider", issuerVersion: packageVersion("oidc-provider"),
                authorizationCodePkce: true, issuerMismatchRejected: true,
                wrongAudienceRejected: true, insufficientScopeRejected: true, launcherTokenRejected: true,
                crossOriginRejected: true, rootMetadataFallbackVerified: true,
                streamableHttpVerbsVerified: true, introspectionCacheVerified: true,
              },
            },
          };
        } catch (error) {
          await client.close();
          throw error;
        }
      },
    };
  } catch (error) {
    await close();
    throw error;
  }
}
