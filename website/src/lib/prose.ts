/**
 * `phrases` as one list in running text: "a", "a and b", "a, b and c". When a phrase holds a comma or an "and" of
 * its own, the items are parted by semicolons, "a and b; c; and d", so a reader can tell where each ends.
 */
export function listed(phrases: string[]): string {
	if (phrases.length < 2) return phrases.join('');
	const long = phrases.some((phrase) => phrase.includes(',') || / and /.test(phrase));
	const [between, last] = long ? ['; ', '; and '] : [', ', ' and '];
	return `${phrases.slice(0, -1).join(between)}${last}${phrases[phrases.length - 1]}`;
}
