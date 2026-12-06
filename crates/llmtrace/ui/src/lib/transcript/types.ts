import type { SessionExportRecord } from '$lib/api/types';
import type { ToolDeclaration, ToolSet } from './tools';

export type ExportHeader = Extract<SessionExportRecord, { type: 'session' }>;
export type ExportRequest = Extract<SessionExportRecord, { type: 'request' }>;
export type ExportEnd = Extract<SessionExportRecord, { type: 'end' }>;

export interface ParsedMessage {
	role: string;
	label?: string;
	content: string;
	/** Exact normalized message, including tool IDs and non-text content. Never match on display text. */
	identity: string;
}
export interface ParsedRequest {
	/** Null when the request body could not be decoded; never inherit another request's tools. */
	tools: ToolDeclaration[] | null;
	input: ParsedMessage[];
	output: ParsedMessage[];
	/** Provider-managed history is not a full snapshot and cannot establish a reusable prefix. */
	context: 'snapshot' | 'provider-managed';
	inputComplete: boolean;
	outputComplete: boolean;
	notices: string[];
	/** Multiple choices are alternatives, not one conversation path. */
	outputBranches: ParsedMessage[][];
}
export interface TranscriptMessage {
	id: string;
	role: string;
	label?: string;
	content: string;
}
export interface ContextNode {
	id: number;
	parent: number;
	messageId: string;
}
export interface TranscriptBlock {
	toolSetId: number | null;
	toolsChanged: boolean;
	id: string;
	createdAt: string;
	messages: TranscriptMessage[];
	reusedCount: number;
	reusedNode: number;
	/** Leading reused system/developer chain when both system and conversation prefixes were reused. */
	reusedSystemNode?: number;
	/** True when leading system/developer instructions changed relative to the previous snapshot. */
	systemChanged?: boolean;
	/** True when this request branched from an earlier node rather than continuing the immediately preceding tip. */
	branched?: boolean;
	/** Request ID that originally produced the branch ancestor node, if branched. */
	branchFromRequestId?: string;
	notices: string[];
}
export type TranscriptEvent =
	| { type: 'header'; header: ExportHeader }
	| { type: 'request'; block: TranscriptBlock; nodes: ContextNode[]; toolSet?: ToolSet }
	| { type: 'batch'; events: Extract<TranscriptEvent, { type: 'request' }>[] }
	| { type: 'end'; end: ExportEnd }
	| { type: 'error'; message: string; status?: number };
