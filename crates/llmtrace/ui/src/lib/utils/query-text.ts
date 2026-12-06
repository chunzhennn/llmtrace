import type {
	AggregateFn,
	DatasetSpec,
	FieldSpec,
	FilterExpr,
	QueryAggregate,
	QueryFilter,
	QueryOp,
	QueryOrder,
	QuerySchema,
	StructuredQueryRequest
} from '$lib/api/types';
import { isRfc3339Timestamp } from './query';

/** The editor language maps only to the existing structured query API. */
export class QueryTextError extends Error {
	constructor(message: string, public from: number, public to: number = from + 1) {
		super(message);
	}
}

export interface QueryToken {
	kind: 'word' | 'identifier' | 'string' | 'number' | 'symbol' | 'comment';
	text: string;
	from: number;
	to: number;
}

const AGGREGATE_FNS = new Set<AggregateFn>(['count', 'sum', 'avg', 'min', 'max', 'p95']);

/** Keep offsets for editor diagnostics. Tolerant scanning is used by completion. */
export function queryTokens(text: string, tolerant = false, includeComments = false): QueryToken[] {
	const tokens: QueryToken[] = [];
	let i = 0;
	while (i < text.length) {
		if (/\s/.test(text[i])) { i++; continue; }
		if (text.startsWith('--', i)) {
			const from = i;
			const end = text.indexOf('\n', i);
			i = end < 0 ? text.length : end + 1;
			if (includeComments) tokens.push({ kind: 'comment', text: text.slice(from, i), from, to: i });
			continue;
		}
		if (text.startsWith('/*', i)) {
			const from = i;
			const end = text.indexOf('*/', i + 2);
			if (end < 0 && !tolerant) throw new QueryTextError('Close the comment with */.', i, text.length);
			i = end < 0 ? text.length : end + 2;
			if (includeComments) tokens.push({ kind: 'comment', text: text.slice(from, i), from, to: i });
			continue;
		}
		const from = i;
		if (text[i] === "'" || text[i] === '"') {
			const quote = text[i++];
			let value = '';
			let closed = false;
			while (i < text.length) {
				if (text[i] === quote) {
					if (text[i + 1] === quote) { value += quote; i += 2; }
					else { i++; closed = true; break; }
				} else value += text[i++];
			}
			if (!closed && !tolerant) throw new QueryTextError(`Close the ${quote === "'" ? 'string' : 'identifier'} with ${quote}.`, from, i);
			tokens.push({ kind: quote === "'" ? 'string' : 'identifier', text: value, from, to: i });
			continue;
		}
		const number = /^-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/.exec(text.slice(i));
		if (number) {
			i += number[0].length;
			tokens.push({ kind: 'number', text: number[0], from, to: i });
			continue;
		}
		const word = /^[a-zA-Z_][a-zA-Z0-9_.-]*/.exec(text.slice(i));
		if (word) {
			i += word[0].length;
			tokens.push({ kind: 'word', text: word[0], from, to: i });
			continue;
		}
		const symbol = /^(?:>=|<=|!=|<>|[*,;=<>()])/.exec(text.slice(i));
		if (!symbol && !tolerant) throw new QueryTextError(`Unexpected character ${JSON.stringify(text[i])}.`, i);
		i += symbol?.[0].length ?? 1;
		tokens.push({ kind: 'symbol', text: text.slice(from, i), from, to: i });
	}
	return tokens;
}

export const queryOperators: Record<QueryOp, string> = {
	eq: '=', ne: '!=', gt: '>', gte: '>=', lt: '<', lte: '<=',
	contains: 'CONTAINS', in: 'IN', not_in: 'NOT IN', is_null: 'IS NULL', is_not_null: 'IS NOT NULL'
};

export function queryField(schema: QuerySchema, dataset: DatasetSpec, name: string): FieldSpec | undefined {
	const field = dataset.fields.find((f) => f.name === name);
	if (field) return field;
	const plugin = schema.plugin_metadata;
	if (dataset.name !== plugin.dataset || !name.startsWith(plugin.field_prefix)) return;
	const parts = name.slice(plugin.field_prefix.length).split('.');
	if (parts.length > plugin.max_segments || parts.some((p) =>
		!p || p.length > plugin.max_segment_bytes || !/^[a-zA-Z0-9_-]+$/.test(p))) return;
	return { name, filter_kind: plugin.filter_kind, operators: plugin.operators };
}

const byteLength = (value: string) => new TextEncoder().encode(value).length;

function safeJsonNumbers(value: unknown): boolean {
	if (typeof value === 'number') return Number.isFinite(value) && (!Number.isInteger(value) || Number.isSafeInteger(value));
	if (value && typeof value === 'object') return Object.values(value).every(safeJsonNumbers);
	return true;
}

function defaultAggAlias(fn: AggregateFn, field?: string): string {
	if (!field || field === '*') return fn;
	return `${fn}_${field.replace(/[^a-zA-Z0-9]/g, '_')}`.slice(0, 64);
}

export function parseQueryText(text: string, schema: QuerySchema): StructuredQueryRequest {
	const tokens = queryTokens(text);
	let index = 0;
	const peek = (offset = 0) => tokens[index + offset];
	const fail = (message: string, token = peek()): never => {
		throw new QueryTextError(message, token?.from ?? text.length, token?.to ?? text.length);
	};
	const keyword = (word: string) => {
		if (peek()?.kind === 'word' && peek().text.toUpperCase() === word) { index++; return true; }
		return false;
	};
	const symbol = (value: string) => {
		if (peek()?.kind === 'symbol' && peek().text === value) { index++; return true; }
		return false;
	};
	const expect = (word: string) => { if (!keyword(word)) fail(`Expected ${word}.`); };
	const expectSymbol = (value: string) => { if (!symbol(value)) fail(`Expected ${value}.`); };
	const identifier = () => {
		const token = peek();
		if (!token || !['word', 'identifier'].includes(token.kind)) fail('Expected a dataset or field name.');
		index++;
		return { ...token, text: token.kind === 'word' ? token.text.toLowerCase() : token.text };
	};

	interface ParsedAgg {
		token: QueryToken;
		fn: AggregateFn;
		fieldToken?: QueryToken;
		alias?: string;
	}

	expect('SELECT');
	const all = symbol('*');
	const selected: QueryToken[] = [];
	const parsedAggs: ParsedAgg[] = [];
	if (!all) {
		do {
			const maybeFn = peek();
			const lowerFn = maybeFn?.kind === 'word' ? maybeFn.text.toLowerCase() : '';
			if (AGGREGATE_FNS.has(lowerFn as AggregateFn) && peek(1)?.kind === 'symbol' && peek(1)?.text === '(') {
				const fnToken = peek()!;
				index += 2; // consume fn and '('
				let fieldToken: QueryToken | undefined;
				if (symbol('*')) {
					if (lowerFn !== 'count') fail(`${fnToken.text.toUpperCase()}(*) is only supported for COUNT.`, fnToken);
				} else {
					fieldToken = identifier();
				}
				expectSymbol(')');
				let alias: string | undefined;
				if (keyword('AS')) {
					const aliasTok = identifier();
					if (!/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(aliasTok.text) || aliasTok.text.length > 64) {
						fail(`Invalid alias "${aliasTok.text}".`, aliasTok);
					}
					alias = aliasTok.text;
				}
				parsedAggs.push({ token: fnToken, fn: lowerFn as AggregateFn, fieldToken, alias });
			} else {
				selected.push(identifier());
			}
		} while (symbol(','));
	}

	expect('FROM');
	const source = identifier();
	const dataset = schema.datasets.find((d) => d.name === source.text);
	if (!dataset) fail(`Unknown dataset "${source.text}". Choose ${schema.datasets.map((d) => d.name).join(', ')}.`, source);

	const requireField = (token: QueryToken) => {
		const field = queryField(schema, dataset!, token.text);
		if (!field) fail(`Unknown field "${token.text}" in ${dataset!.name}.`, token);
		return field!;
	};

	selected.forEach(requireField);

	const aggregates: QueryAggregate[] = [];
	for (const agg of parsedAggs) {
		let fieldSpec: FieldSpec | undefined;
		if (agg.fieldToken) fieldSpec = requireField(agg.fieldToken);
		if ((agg.fn === 'sum' || agg.fn === 'avg' || agg.fn === 'p95') && fieldSpec?.filter_kind !== 'int') {
			fail(`${agg.fn.toUpperCase()} requires an integer field.`, agg.fieldToken ?? agg.token);
		}
		if ((agg.fn === 'min' || agg.fn === 'max') && !['int', 'timestamp', 'text'].includes(fieldSpec?.filter_kind ?? '')) {
			fail(`${agg.fn.toUpperCase()} is not supported for ${fieldSpec?.name ?? 'that field'}.`, agg.fieldToken ?? agg.token);
		}
		aggregates.push({
			fn: agg.fn,
			...(agg.fieldToken ? { field: agg.fieldToken.text } : {}),
			...(agg.alias ? { alias: agg.alias } : {})
		});
	}

	const fields = [...new Set(all ? dataset!.fields.map((f) => f.name) : selected.map((f) => f.text))];
	if (fields.length + aggregates.length > schema.limits.max_fields) {
		fail(`Select at most ${schema.limits.max_fields} fields.`, source);
	}

	const literal = (): unknown => {
		const token = peek();
		if (!token) fail('Expected a quoted string, number, TRUE, FALSE, or JSON literal.');
		if (keyword('JSON')) {
			const value = peek();
			if (value?.kind !== 'string') fail('Write JSON followed by a single-quoted JSON value.');
			index++;
			let parsed: unknown;
			try { parsed = JSON.parse(value.text); }
			catch { fail('Invalid JSON literal.', value); }
			if (parsed === null) fail('Standalone JSON null is not supported. Use IS NULL or IS NOT NULL.', value);
			if (!safeJsonNumbers(parsed)) fail('JSON numbers must be finite and integers must be within the safe integer range.', value);
			return parsed;
		}
		if (keyword('TRUE')) return true;
		if (keyword('FALSE')) return false;
		if (token.kind === 'string') { index++; return token.text; }
		if (token.kind === 'number') {
			index++;
			const value = Number(token.text);
			if (!Number.isFinite(value)) fail('Enter a finite number.', token);
			if (Number.isInteger(value) && !Number.isSafeInteger(value)) fail('Number exceeds the safe integer range.', token);
			return value;
		}
		fail('Quote text with single quotes. Use IS NULL / IS NOT NULL for missing values.', token);
	};

	const validateTypedValue = (field: FieldSpec, nameToken: QueryToken, valueToken: QueryToken | undefined, value: unknown) => {
		const kind = field.filter_kind;
		if (kind === 'int' && (typeof value !== 'number' || !Number.isSafeInteger(value))) fail(`${nameToken.text} needs a safe integer.`, valueToken);
		if (kind === 'bool' && typeof value !== 'boolean') fail(`${nameToken.text} needs TRUE or FALSE.`, valueToken);
		if (['text', 'text_array', 'uuid', 'timestamp'].includes(kind ?? '') && typeof value !== 'string') fail(`${nameToken.text} needs a single-quoted string.`, valueToken);
		if (kind === 'uuid' && !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(String(value))) fail(`${nameToken.text} needs a UUID.`, valueToken);
		if (kind === 'timestamp' && !isRfc3339Timestamp(String(value))) fail(`${nameToken.text} needs an RFC3339 timestamp with a timezone, e.g. '2026-09-22T00:00:00+08:00'.`, valueToken);
		const isJson = kind === 'json' || kind === 'json_path';
		const size = byteLength(isJson ? JSON.stringify(value) : String(value));
		if (size > (isJson ? schema.limits.max_json_value_bytes : schema.limits.max_string_value_bytes)) fail('Filter value exceeds the allowed size.', valueToken);
	};

	let filterLeafCount = 0;
	let hasBooleanComplex = false;
	const maxDepth = schema.limits.max_filter_depth ?? 8;
	const maxInValues = schema.limits.max_in_values ?? 64;

	const parseCondition = (): FilterExpr => {
		const name = identifier();
		const field = requireField(name);
		let op: QueryOp;
		if (keyword('IS')) {
			op = keyword('NOT') ? 'is_not_null' : 'is_null';
			expect('NULL');
		} else if (keyword('NOT')) {
			expect('IN');
			op = 'not_in';
		} else if (keyword('IN')) {
			op = 'in';
		} else if (keyword('CONTAINS')) {
			op = 'contains';
		} else {
			const token = peek();
			const operators: Record<string, QueryOp> = { '=': 'eq', '!=': 'ne', '<>': 'ne', '>': 'gt', '>=': 'gte', '<': 'lt', '<=': 'lte' };
			const found = token?.kind === 'symbol' ? operators[token.text] : undefined;
			if (!found) fail('Expected =, !=, >, >=, <, <=, IN, NOT IN, CONTAINS, or IS [NOT] NULL.');
			op = found!;
			index++;
		}
		if (!field.operators.includes(op)) fail(`${queryOperators[op]} is not supported for ${field.name}.`, name);
		filterLeafCount++;
		if (filterLeafCount > schema.limits.max_filters) fail(`Use at most ${schema.limits.max_filters} filters.`, name);

		if (op === 'is_null' || op === 'is_not_null') {
			return { kind: 'condition', field: name.text, op };
		}
		if (op === 'in' || op === 'not_in') {
			expectSymbol('(');
			const list: unknown[] = [];
			do {
				const valueTok = peek();
				const val = literal();
				validateTypedValue(field, name, valueTok, val);
				list.push(val);
				if (list.length > maxInValues) fail(`IN list must contain at most ${maxInValues} values.`, valueTok);
			} while (symbol(','));
			expectSymbol(')');
			return { kind: 'condition', field: name.text, op, value: list };
		}
		const valueTok = peek();
		const value = literal();
		validateTypedValue(field, name, valueTok, value);
		return { kind: 'condition', field: name.text, op, value };
	};

	const parsePrimary = (depth: number): FilterExpr => {
		if (depth > maxDepth) fail(`Filter nesting depth must be at most ${maxDepth}.`);
		if (keyword('NOT')) {
			hasBooleanComplex = true;
			return { kind: 'not', item: parsePrimary(depth + 1) };
		}
		if (symbol('(')) {
			hasBooleanComplex = true;
			const inner = parseOr(depth + 1);
			expectSymbol(')');
			return inner;
		}
		return parseCondition();
	};

	const parseAnd = (depth: number): FilterExpr => {
		const items: FilterExpr[] = [parsePrimary(depth)];
		while (keyword('AND')) items.push(parsePrimary(depth));
		return items.length === 1 ? items[0] : { kind: 'and', items };
	};

	const parseOr = (depth: number): FilterExpr => {
		const items: FilterExpr[] = [parseAnd(depth)];
		while (keyword('OR')) {
			hasBooleanComplex = true;
			items.push(parseAnd(depth));
		}
		return items.length === 1 ? items[0] : { kind: 'or', items };
	};

	let filters: QueryFilter[] = [];
	let filterExpr: FilterExpr | undefined;
	if (keyword('WHERE')) {
		const expr = parseOr(1);
		if (!hasBooleanComplex) {
			if (expr.kind === 'condition') {
				filters = [{ field: expr.field, op: expr.op, ...(expr.value !== undefined ? { value: expr.value } : {}) }];
			} else if (expr.kind === 'and' && expr.items.every((item) => item.kind === 'condition')) {
				filters = expr.items.map((item) => {
					const c = item as Extract<FilterExpr, { kind: 'condition' }>;
					return { field: c.field, op: c.op, ...(c.value !== undefined ? { value: c.value } : {}) };
				});
			} else {
				filterExpr = expr;
			}
		} else {
			filterExpr = expr;
		}
	}

	const groupBy: string[] = [];
	if (keyword('GROUP')) {
		expect('BY');
		do {
			const name = identifier();
			requireField(name);
			if (!groupBy.includes(name.text)) groupBy.push(name.text);
		} while (symbol(','));
		const maxGroupBy = schema.limits.max_group_by ?? 8;
		if (groupBy.length > maxGroupBy) fail(`Use at most ${maxGroupBy} GROUP BY fields.`);
	}

	const isAggregate = groupBy.length > 0 || aggregates.length > 0;
	if (isAggregate) {
		if (all) fail('SELECT * cannot be combined with GROUP BY or aggregate functions.');
		for (const f of fields) {
			if (!groupBy.includes(f)) {
				fail(`Field "${f}" must appear in GROUP BY when using aggregates.`);
			}
		}
	}

	const aggAliases = new Set(aggregates.map((a) => a.alias ?? defaultAggAlias(a.fn, a.field)));
	const order: QueryOrder[] = [];
	if (keyword('ORDER')) {
		expect('BY');
		do {
			const name = identifier();
			if (isAggregate) {
				if (!groupBy.includes(name.text) && !aggAliases.has(name.text)) {
					fail(`ORDER BY "${name.text}" must match a GROUP BY field or aggregate alias.`, name);
				}
			} else {
				requireField(name);
			}
			const direction = keyword('DESC') ? 'desc' : (keyword('ASC'), 'asc');
			order.push({ field: name.text, direction });
		} while (symbol(','));
	}
	if (order.length > schema.limits.max_order_by) fail(`Use at most ${schema.limits.max_order_by} sort keys.`);

	let limit = 100;
	if (keyword('LIMIT')) {
		const token = peek();
		if (token?.kind !== 'number') fail('LIMIT needs an integer.');
		limit = Number(token.text); index++;
		if (!Number.isSafeInteger(limit) || limit < 1 || limit > schema.limits.max_limit) fail(`LIMIT must be between 1 and ${schema.limits.max_limit}.`, token);
	}
	symbol(';');
	if (peek()) fail('Use one SELECT query with WHERE, optional GROUP BY, ORDER BY and LIMIT. Joins and multiple statements are not supported.');

	const result: StructuredQueryRequest = {
		dataset: dataset!.name,
		...(isAggregate
			? {
					...(groupBy.length ? { group_by: groupBy } : {}),
					...(aggregates.length ? { aggregates } : {})
				}
			: { fields }),
		filters,
		...(filterExpr ? { filter_expr: filterExpr } : {}),
		order_by: order.length
			? order
			: isAggregate
				? []
				: dataset!.default_order.map((o) => ({ ...o })),
		limit
	};
	return result;
}

const quote = (value: string) => `'${value.replaceAll("'", "''")}'`;
const ident = (value: string) => /^[a-z_][a-z0-9_]*$/.test(value) ? value : `"${value.replaceAll('"', '""')}"`;

function formatLiteral(value: unknown): string {
	if (typeof value === 'string') return quote(value);
	if (typeof value === 'boolean') return value ? 'TRUE' : 'FALSE';
	if (typeof value === 'number') return String(value);
	return `JSON ${quote(JSON.stringify(value))}`;
}

function formatFilter(filter: QueryFilter): string {
	const op = queryOperators[filter.op];
	if (filter.op === 'is_null' || filter.op === 'is_not_null') return `${ident(filter.field)} ${op}`;
	if ((filter.op === 'in' || filter.op === 'not_in') && Array.isArray(filter.value)) {
		return `${ident(filter.field)} ${op} (${filter.value.map(formatLiteral).join(', ')})`;
	}
	return `${ident(filter.field)} ${op} ${formatLiteral(filter.value)}`;
}

function formatExpr(expr: FilterExpr): string {
	switch (expr.kind) {
		case 'condition':
			return formatFilter(expr);
		case 'not':
			return `NOT (${formatExpr(expr.item)})`;
		case 'and':
			return `(${expr.items.map(formatExpr).join(' AND ')})`;
		case 'or':
			return `(${expr.items.map(formatExpr).join(' OR ')})`;
	}
}

export function formatQueryText(request: StructuredQueryRequest, schema: QuerySchema): string {
	const dataset = schema.datasets.find((d) => d.name === request.dataset);
	if (!dataset) throw new Error('Choose a dataset.');
	const isAggregate = Boolean(request.group_by?.length || request.aggregates?.length);
	const selectParts: string[] = [];
	if (isAggregate) {
		for (const g of request.group_by ?? []) selectParts.push(ident(g));
		for (const agg of request.aggregates ?? []) {
			const arg = agg.field ? ident(agg.field) : '*';
			const expr = `${agg.fn.toUpperCase()}(${arg})`;
			selectParts.push(agg.alias ? `${expr} AS ${ident(agg.alias)}` : expr);
		}
	} else {
		const fields = request.fields ?? dataset.default_fields;
		for (const f of fields) selectParts.push(ident(f));
	}
	const lines = [`SELECT ${selectParts.join(', ')}`, `FROM ${ident(request.dataset)}`];
	const whereParts: string[] = (request.filters ?? []).map(formatFilter);
	if (request.filter_expr) whereParts.push(formatExpr(request.filter_expr));
	if (whereParts.length) lines.push(`WHERE ${whereParts.join('\n  AND ')}`);
	if (request.group_by?.length) {
		lines.push(`GROUP BY ${request.group_by.map(ident).join(', ')}`);
	}
	const order = request.order_by?.length ? request.order_by : (isAggregate ? [] : dataset.default_order);
	if (order.length) lines.push(`ORDER BY ${order.map((o) => `${ident(o.field)} ${(o.direction ?? 'desc').toUpperCase()}`).join(', ')}`);
	lines.push(`LIMIT ${request.limit ?? 100};`);
	return lines.join('\n');
}

export function queryErrorMessage(error: unknown, text: string): string {
	if (!(error instanceof QueryTextError)) return error instanceof Error ? error.message : 'Invalid query.';
	const before = text.slice(0, error.from).split('\n');
	return `Line ${before.length}, column ${before.at(-1)!.length + 1}: ${error.message}`;
}
