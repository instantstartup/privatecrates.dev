/** `phrases` as one list in running text: "a", "a and b", "a, b and c". */
export function listed(phrases: string[]): string {
	if (phrases.length < 2) return phrases.join('');
	return `${phrases.slice(0, -1).join(', ')} and ${phrases[phrases.length - 1]}`;
}
