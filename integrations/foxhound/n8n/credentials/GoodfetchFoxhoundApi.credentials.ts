// Goodfetch Foxhound HTTP listener credentials for n8n (ADRs 0017, 0027, 0090,
// 0095; spec #611, issue 1524).
import type {
  IAuthenticateGeneric,
  ICredentialTestRequest,
  ICredentialType,
  Icon,
  INodeProperties,
} from "n8n-workflow";
import {
  FOXHOUND_FORM,
  FOXHOUND_PRODUCT,
  DEFAULT_PROTOCOL_VERSION,
  RPC_PATH,
} from "../nodes/GoodfetchFoxhound/rpc.ts";

export class GoodfetchFoxhoundApi implements ICredentialType {
  readonly name = "goodfetchFoxhoundApi";
  readonly displayName = "Goodfetch Foxhound API";
  readonly icon: Icon = {
    light: "file:goodfetchFoxhound.svg",
    dark: "file:goodfetchFoxhound.dark.svg",
  };
  readonly documentationUrl = "https://docs.goodfetch.dev/integrations/n8n";
  readonly properties: INodeProperties[] = [
    {
      displayName: "Base URL",
      name: "baseUrl",
      type: "string",
      default: "http://127.0.0.1:7801",
      required: true,
      placeholder: "http://127.0.0.1:7801",
      description: "Base URL of the Foxhound Daemon HTTP JSON-RPC listener",
    },
    {
      displayName: "Bearer Token",
      name: "token",
      type: "string",
      typeOptions: { password: true },
      default: "",
      required: true,
      description: "Bearer token configured on the Foxhound Daemon HTTP listener",
    },
    {
      displayName: "Protocol Version",
      name: "protocolVersion",
      type: "string",
      default: DEFAULT_PROTOCOL_VERSION,
      description: "Goodfetch protocol minor version sent in the Goodfetch-Protocol header",
    },
  ];

  readonly authenticate: IAuthenticateGeneric = {
    type: "generic",
    properties: {
      headers: {
        Authorization: "=Bearer {{$credentials.token}}",
        "Goodfetch-Protocol": "={{$credentials.protocolVersion || '0.1'}}",
        "Goodfetch-Product": FOXHOUND_PRODUCT,
        "Goodfetch-Form": FOXHOUND_FORM,
      },
    },
  };

  readonly test: ICredentialTestRequest = {
    request: {
      baseURL: "={{$credentials.baseUrl}}",
      url: RPC_PATH,
      method: "POST",
      headers: {
        "Content-Type": "application/json",
      },
      body: {
        jsonrpc: "2.0",
        id: 1,
        method: "daemon.status",
        params: {},
      },
    },
  };
}
