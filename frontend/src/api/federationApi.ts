import { httpClient, type HttpClient } from "./httpClient";

export interface FailureDomainMetadata {
  provider: string;
  region: string;
  jurisdiction: string;
  siteClass: string;
}

export interface FederationPeerRecord {
  fleetId: string;
  displayName: string;
  endpoint: string;
  expectedRootFingerprint: string;
  state: "PENDING" | "VERIFIED" | "ACTIVE" | "SUSPENDED" | "REVOKED" | string;
  custodyMode: "COLD_CUSTODY" | "RECOVERY_CAPABLE" | string;
  failureDomainMetadata: FailureDomainMetadata;
  pinnedAt: string;
  updatedAt: string;
  verifiedAt?: string;
  lastTransitionReason?: string;
  revision: number;
}

export interface FederationTopologyEdge {
  id: string;
  source: string;
  target: string;
  state: string;
  custodyMode: string;
  verified: boolean;
  failureDomain: string;
}

export interface FederationLocalNode {
  fleetId: string;
  configured: boolean;
  rootFingerprint: string;
  custodyMode: string;
  failureDomain: FailureDomainMetadata;
  keyCustody: string;
}

export interface FederationTopologyResponse {
  ok: boolean;
  schemaVersion: string;
  generatedAt: string;
  localNode: FederationLocalNode;
  peers: FederationPeerRecord[];
  edges: FederationTopologyEdge[];
  wireSnapshot: {
    status?: string;
    wireCompatibility?: string[];
    readiness?: string;
    snapshotDigest?: string;
  };
  summary: {
    totalPeers: number;
    activePeers: number;
    verifiedPeers: number;
    pendingPeers: number;
    suspendedPeers: number;
    revokedPeers: number;
    recoveryCapablePeers: number;
    distinctFailureDomains: number;
    readiness: string;
  };
  securityPosture: {
    tofuDisabled: boolean;
    privateKeysExposed: boolean;
    keyCustody: string;
    allowedTransitions: string[];
  };
}

export interface PinFederationPeerInput {
  fleetId: string;
  displayName?: string;
  endpoint: string;
  expectedRootFingerprint: string;
  custodyMode: "COLD_CUSTODY" | "RECOVERY_CAPABLE";
  failureDomainMetadata: FailureDomainMetadata;
}

export async function fetchFederationTopology(
  client: HttpClient = httpClient,
): Promise<FederationTopologyResponse> {
  return client.json<FederationTopologyResponse>("/api/workspace/federation/topology");
}

export async function pinFederationPeer(
  input: PinFederationPeerInput,
  client: HttpClient = httpClient,
): Promise<{ ok: boolean; peer: FederationPeerRecord; topology: FederationTopologyResponse }> {
  return client.postJson("/api/workspace/federation/peers", input);
}

export async function transitionFederationPeer(
  fleetId: string,
  input: {
    action: "verify" | "activate" | "suspend" | "resume" | "revoke";
    observedRootFingerprint?: string;
    reason?: string;
  },
  client: HttpClient = httpClient,
): Promise<{ ok: boolean; peer: FederationPeerRecord; topology: FederationTopologyResponse }> {
  return client.postJson(
    `/api/workspace/federation/peers/${encodeURIComponent(fleetId)}/transition`,
    input,
  );
}
