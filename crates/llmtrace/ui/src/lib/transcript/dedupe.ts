import type { ContextNode, ExportRequest, ParsedMessage, ParsedRequest, TranscriptBlock, TranscriptMessage } from './types';
import { canonical } from './parse';
import { describeTools, type ToolSet } from './tools';

interface Node extends ContextNode {
	requestId: string;
	children: Map<string, Node>;
}

/**
 * Compact 128-bit fingerprint + byte length for trie edge keys so large message
 * payloads are never duplicated as V8 Map keys across deep conversation trees.
 */
export function identityFingerprint(identity: string): string {
	let h1 = 0x811c9dc5;
	let h2 = 0x01000193;
	let h3 = 0x9e3779b9;
	let h4 = 0x85ebca6b;
	for (let i = 0; i < identity.length; i++) {
		const c = identity.charCodeAt(i);
		h1 = Math.imul(h1 ^ c, 0x01000193);
		h2 = Math.imul(h2 ^ (c + i), 0x85ebca6b);
		h3 = Math.imul(h3 ^ (c + (i << 1)), 0xc2b2ae35);
		h4 = Math.imul(h4 ^ ((c << 5) ^ i), 0x27d4eb2f);
	}
	const hex = (n: number) => (n >>> 0).toString(16).padStart(8, '0');
	return `${identity.length}:${hex(h1)}${hex(h2)}${hex(h3)}${hex(h4)}`;
}

const isLeadingSystem = (role: string): boolean => role === 'system' || role === 'developer';

function splitLeadingSystem(messages: ParsedMessage[]): {
	system: ParsedMessage[];
	conversation: ParsedMessage[];
} {
	let idx = 0;
	while (idx < messages.length && isLeadingSystem(messages[idx].role)) idx++;
	return {
		system: messages.slice(0, idx),
		conversation: messages.slice(idx)
	};
}

/**
 * A prefix trie with a decoupled leading-system channel and compact hashed edge keys.
 * A branch is never spliced into another path, and volatile system prompt edits no longer
 * invalidate the entire unchanged conversation prefix beneath them.
 */
export class TranscriptHistory {
	private root: Node = { id: 0, parent: 0, messageId: '', requestId: '', children: new Map() };
	private systemRoot: Node = { id: 0, parent: 0, messageId: '', requestId: '', children: new Map() };
	private nextNode = 1;
	private toolSets = new Map<string, ToolSet>();
	private previousToolSet: number | null = null;
	private lastTipNodeIds = new Set<number>();
	private lastSystemKey: string | null = null;

	add(record: ExportRequest, parsed: ParsedRequest): { block: TranscriptBlock; nodes: ContextNode[]; toolSet?: ToolSet } {
		let toolSet: ToolSet | undefined;
		let toolSetId: number | null = null;
		let toolsChanged = false;
		if (parsed.tools !== null) {
			const key = identityFingerprint(canonical(parsed.tools));
			let known = this.toolSets.get(key);
			if (!known) {
				known = { id: this.toolSets.size + 1, tools: describeTools(parsed.tools) };
				this.toolSets.set(key, known);
				toolSet = known;
			}
			toolSetId = known.id;
			toolsChanged = toolSetId !== this.previousToolSet && (known.tools.length > 0 || this.previousToolSet !== null);
		}
		this.previousToolSet = toolSetId;

		const nodes: ContextNode[] = [];
		const messages: TranscriptMessage[] = [];
		let ordinal = 0;
		const emit = (message: ParsedMessage) => {
			const shown = { id: `${record.request.id}:${ordinal++}`, role: message.role, label: message.label, content: message.content };
			messages.push(shown);
			return shown.id;
		};
		const edge = (parent: Node, message: ParsedMessage, messageId: string): Node => {
			const key = identityFingerprint(message.identity);
			let node = parent.children.get(key);
			if (!node) {
				node = { id: this.nextNode++, parent: parent.id, messageId, requestId: record.request.id, children: new Map() };
				parent.children.set(key, node);
				nodes.push({ id: node.id, parent: node.parent, messageId });
			}
			return node;
		};

		const remember = parsed.inputComplete && parsed.context === 'snapshot';
		const { system: leadingSystem, conversation } = splitLeadingSystem(parsed.input);

		let systemChanged = false;
		let reusedCount = 0;
		let reusedNode = 0;

		// Match leading system/developer prompt channel independently so a dynamic timestamp or
		// workspace path in the system prompt does not destroy prefix deduplication of the turns.
		let sysCurrent = this.systemRoot;
		let sysMatching = remember;
		let sysReusedCount = 0;
		let sysReusedNode = 0;
		if (leadingSystem.length > 0) {
			const sysKey = leadingSystem.map((m) => identityFingerprint(m.identity)).join('|');
			if (remember && this.lastSystemKey !== null && this.lastSystemKey !== sysKey) {
				systemChanged = true;
			}
			for (const message of leadingSystem) {
				const known = sysMatching ? sysCurrent.children.get(identityFingerprint(message.identity)) : undefined;
				if (known) {
					sysCurrent = known;
					sysReusedCount++;
					sysReusedNode = known.id;
				} else {
					sysMatching = false;
					const id = emit(message);
					if (remember) sysCurrent = edge(sysCurrent, message, id);
				}
			}
			if (remember) this.lastSystemKey = sysKey;
		} else if (remember && this.lastSystemKey !== null) {
			systemChanged = true;
			this.lastSystemKey = null;
		}

		// Match conversation turns against the main prefix trie.
		let current = this.root;
		let convMatching = remember;
		let convReusedCount = 0;
		let convReusedNode = 0;
		let branchAnchor: Node | undefined;
		let anchorHadChildren = false;
		for (const message of conversation) {
			const known = convMatching ? current.children.get(identityFingerprint(message.identity)) : undefined;
			if (known) {
				current = known;
				convReusedCount++;
				convReusedNode = known.id;
				branchAnchor = known;
				anchorHadChildren = known.children.size > 0;
			} else {
				convMatching = false;
				const id = emit(message);
				if (remember) current = edge(current, message, id);
			}
		}

		// Keep separate system and conversation chains when both prefixes are reused so
		// expanding the folded section restores all reused messages in exact order.
		reusedCount = sysReusedCount + convReusedCount;
		let reusedSystemNode: number | undefined;
		if (convReusedNode !== 0 && sysReusedNode !== 0) {
			reusedSystemNode = sysReusedNode;
			reusedNode = convReusedNode;
		} else {
			reusedNode = convReusedNode || sysReusedNode;
		}

		// Detect whether this request branched from an earlier turn rather than continuing
		// the immediately preceding request's output tip.
		const branched =
			remember &&
			branchAnchor !== undefined &&
			this.lastTipNodeIds.size > 0 &&
			!this.lastTipNodeIds.has(branchAnchor.id) &&
			anchorHadChildren;
		const branchFromRequestId = branched && branchAnchor && branchAnchor.requestId && branchAnchor.requestId !== record.request.id
			? branchAnchor.requestId
			: undefined;

		// Outputs are new generation attempts, even if their text happens to repeat.
		const outputIds = new Map<ParsedMessage, string>();
		for (const message of parsed.output) outputIds.set(message, emit(message));

		const nextTips = new Set<number>();
		if (remember && parsed.outputComplete) {
			for (const branch of parsed.outputBranches) {
				let tip = current;
				for (const message of branch) tip = edge(tip, message, outputIds.get(message)!);
				nextTips.add(tip.id);
			}
		} else if (remember) {
			nextTips.add(current.id);
		}
		if (nextTips.size > 0) this.lastTipNodeIds = nextTips;

		return {
			block: {
				id: record.request.id,
				createdAt: record.request.started_at,
				toolSetId,
				toolsChanged,
				messages,
				reusedCount,
				reusedNode,
				...(reusedSystemNode !== undefined ? { reusedSystemNode } : {}),
				...(systemChanged ? { systemChanged: true } : {}),
				...(branched ? { branched: true, ...(branchFromRequestId ? { branchFromRequestId } : {}) } : {}),
				notices: parsed.notices
			},
			nodes,
			toolSet
		};
	}
}
