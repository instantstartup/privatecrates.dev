import type { AppInstallation, StorageFlag } from '$lib/api';

const SHOULD_REACH_STORAGE_ONLY = 'It can write, so it should reach the storage repository only.';

function repositories(n: number): string {
	return n === 1 ? '1 repository' : `${n} repositories`;
}

/** The warning for what is wrong with the storage App's installation; `total` is how many repositories it reaches. */
export function flagText(flag: StorageFlag, total: number): string {
	switch (flag) {
		case 'all_repositories':
			return `The storage App can reach every repository. ${SHOULD_REACH_STORAGE_ONLY}`;
		case 'several_repositories':
			return `The storage App can reach ${repositories(total)}. ${SHOULD_REACH_STORAGE_ONLY}`;
		case 'no_repository':
			return 'The storage App can reach no repository. Select the storage repository.';
		case 'code_repository':
			return 'The storage App’s repository holds a Cargo.toml: it looks like a code repository. Crates should be stored in a repository of their own.';
	}
}

/** How the installation chose its repositories, and how many. */
export function reachText(inst: Pick<AppInstallation, 'selection' | 'total'>): string {
	return inst.selection === 'all'
		? 'Installed on all repositories'
		: `Installed on ${inst.total} selected ${inst.total === 1 ? 'repository' : 'repositories'}`;
}

/** How many selected repositories the list leaves out: the server sends the first 100. */
export function notListed(inst: Pick<AppInstallation, 'selection' | 'repositories' | 'total'>): number {
	return inst.selection === 'all' ? 0 : Math.max(0, inst.total - inst.repositories.length);
}
