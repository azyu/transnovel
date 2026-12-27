import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

import { evaluateAdvisories, parseExceptions } from './check-advisories.mjs';

const TODAY = '2026-12-13';
const scriptPath = fileURLToPath(new URL('./check-advisories.mjs', import.meta.url));

function pnpmReport(advisories = {}, totalDependencies = 406) {
  const vulnerabilities = { info: 0, low: 0, moderate: 0, high: 0, critical: 0 };
  for (const advisory of Object.values(advisories)) vulnerabilities[advisory.severity] += 1;
  return JSON.stringify({
    advisories,
    metadata: {
      vulnerabilities,
      dependencies: 29,
      devDependencies: 361,
      optionalDependencies: 54,
      totalDependencies,
    },
  });
}

function pnpmAdvisory(id, moduleName, version, severity, ghsa) {
  return {
    [id]: {
      findings: [{ version, paths: [`.>${moduleName}`], dev: true, optional: false, bundled: false }],
      id,
      title: `fixture ${severity} advisory`,
      module_name: moduleName,
      vulnerable_versions: `<=${version}`,
      severity,
      github_advisory_id: ghsa,
      url: `https://github.com/advisories/${ghsa}`,
    },
  };
}

const viteHigh = pnpmAdvisory(9900001, 'vite', '8.3.8', 'high', 'GHSA-fix0-test-0001');
const postcssModerate = pnpmAdvisory(9900002, 'postcss', '8.5.33', 'moderate', 'GHSA-fix0-test-0002');

function cargoPackage(name, version) {
  return { name, version, source: 'registry+https://github.com/rust-lang/crates.io-index' };
}

function cargoReport({ list = [], warnings = {}, dependencyCount = 640 } = {}) {
  return JSON.stringify({
    database: { 'advisory-count': 1, 'last-commit': null, 'last-updated': null },
    lockfile: { 'dependency-count': dependencyCount },
    settings: {},
    vulnerabilities: { found: list.length > 0, count: list.length, list },
    warnings,
  });
}

const tokioVulnerability = {
  advisory: { id: 'RUSTSEC-2099-0001', package: 'tokio', title: 'fixture vulnerability', cvss: null },
  versions: { patched: ['>=1.99.0'], unaffected: [] },
  package: cargoPackage('tokio', '1.48.0'),
};

const unmaintainedWarning = {
  kind: 'unmaintained',
  advisory: { id: 'RUSTSEC-2099-0002', package: 'gtk', title: 'fixture unmaintained', cvss: null },
  package: cargoPackage('gtk', '0.18.2'),
};

const yankedWarning = { kind: 'yanked', advisory: null, package: cargoPackage('foo', '0.1.0') };

function exception(overrides = {}) {
  return {
    ecosystem: 'pnpm',
    id: 'GHSA-fix0-test-0001',
    package: 'vite',
    reason: 'dev server only; not shipped in the app bundle',
    issue: '#999',
    expires: '2027-01-31',
    ...overrides,
  };
}

function exceptionsWith(...entries) {
  return parseExceptions(JSON.stringify({ exceptions: entries }), TODAY);
}

function evaluate(ecosystem, reportSource, toolExitCode, exceptions = []) {
  return evaluateAdvisories({ ecosystem, reportSource, toolExitCode, exceptions });
}

test('pnpm report without advisories is clean', () => {
  const result = evaluate('pnpm', pnpmReport(), 0);
  assert.equal(result.status, 'clean');
  assert.match(result.lines[0], /scanned 406 dependencies; advisories found: 0/);
});

test('pnpm high advisory fails with the advisory identifier and package', () => {
  const result = evaluate('pnpm', pnpmReport({ ...viteHigh, ...postcssModerate }), 1);
  assert.equal(result.status, 'violation');
  const errors = result.lines.filter((line) => line.startsWith('::error::'));
  assert.deepEqual(errors, ['::error::pnpm advisory GHSA-fix0-test-0001 vite@8.3.8 [high] fixture high advisory']);
  assert.ok(result.lines.some((line) => line.includes('below threshold: GHSA-fix0-test-0002 postcss@8.5.33')));
});

test('pnpm critical advisory fails', () => {
  const critical = pnpmAdvisory(9900003, 'esbuild', '0.27.0', 'critical', 'GHSA-fix0-test-0003');
  assert.equal(evaluate('pnpm', pnpmReport(critical), 1).status, 'violation');
});

test('pnpm moderate advisory stays below the threshold although pnpm exits 1', () => {
  const result = evaluate('pnpm', pnpmReport(postcssModerate), 1);
  assert.equal(result.status, 'clean');
  assert.ok(result.lines.some((line) => line.startsWith('notice: below threshold: GHSA-fix0-test-0002')));
});

test('pnpm registry error report is unavailable, not clean', () => {
  const report = JSON.stringify({
    error: {
      code: 'ERR_PNPM_AUDIT_BAD_RESPONSE',
      message: 'The audit endpoint responded with 503: Service Unavailable',
    },
  });
  const result = evaluate('pnpm', report, 1);
  assert.equal(result.status, 'unavailable');
  assert.match(result.lines[0], /ERR_PNPM_AUDIT_BAD_RESPONSE/);
});

test('empty, truncated or non-object reports are unavailable', () => {
  for (const source of ['', '{"advisories": {', '[]', 'null']) {
    assert.equal(evaluate('pnpm', source, 0).status, 'unavailable', `pnpm: ${JSON.stringify(source)}`);
    assert.equal(evaluate('cargo', source, 0).status, 'unavailable', `cargo: ${JSON.stringify(source)}`);
  }
});

test('a report that scanned no dependencies is unavailable', () => {
  assert.equal(evaluate('pnpm', pnpmReport({}, 0), 0).status, 'unavailable');
  assert.equal(evaluate('cargo', cargoReport({ dependencyCount: 0 }), 0).status, 'unavailable');
});

test('a failing tool exit without advisories is unavailable', () => {
  assert.equal(evaluate('pnpm', pnpmReport(), 1).status, 'unavailable');
  assert.equal(evaluate('cargo', cargoReport({ warnings: { unmaintained: [unmaintainedWarning] } }), 1).status, 'unavailable');
});

test('abnormal tool exits cannot pass with a partial or excepted report', () => {
  const exceptions = exceptionsWith(exception({ ecosystem: 'cargo', id: 'RUSTSEC-2099-0001', package: 'tokio' }));
  for (const code of [2, 137]) {
    assert.equal(evaluate('pnpm', pnpmReport(postcssModerate), code).status, 'unavailable');
    assert.equal(evaluate('cargo', cargoReport({ list: [tokioVulnerability] }), code, exceptions).status, 'unavailable');
  }
});

test('a pnpm report missing the details for a reported severity is unavailable', () => {
  for (const severity of ['high', 'critical']) {
    const report = JSON.parse(pnpmReport(postcssModerate));
    report.metadata.vulnerabilities[severity] = 1;
    assert.equal(evaluate('pnpm', JSON.stringify(report), 1).status, 'unavailable');
  }
});

test('one excepted advisory cannot hide a missing advisory of the same severity', () => {
  const report = JSON.parse(pnpmReport(viteHigh));
  report.metadata.vulnerabilities.high = 2;
  const result = evaluate('pnpm', JSON.stringify(report), 1, exceptionsWith(exception()));
  assert.equal(result.status, 'unavailable');
});

test('a pnpm advisory counts once across multiple affected versions and paths', () => {
  const report = JSON.parse(pnpmReport(viteHigh));
  report.advisories[9900001].findings.push({ version: '8.3.7', paths: ['.>dev>vite', '.>tool>vite'] });
  const result = evaluate('pnpm', JSON.stringify(report), 1, exceptionsWith(exception()));
  assert.equal(result.status, 'clean');
});

test('an advisory without an identifier is unavailable', () => {
  const advisory = pnpmAdvisory(9900004, 'vite', '8.3.8', 'high', 'GHSA-fix0-test-0004');
  delete advisory[9900004].github_advisory_id;
  assert.equal(evaluate('pnpm', pnpmReport(advisory), 1).status, 'unavailable');
});

test('an active exception lets the advisory pass and names its issue', () => {
  const result = evaluate('pnpm', pnpmReport(viteHigh), 1, exceptionsWith(exception()));
  assert.equal(result.status, 'clean');
  assert.ok(result.lines.some((line) => line.startsWith('notice: excepted until 2027-01-31 (#999): GHSA-fix0-test-0001')));
});

test('an exception for another package does not match', () => {
  const result = evaluate('pnpm', pnpmReport(viteHigh), 1, exceptionsWith(exception({ package: 'vitest' })));
  assert.equal(result.status, 'violation');
});

test('an expired exception fails again and says so', () => {
  const result = evaluate('pnpm', pnpmReport(viteHigh), 1, exceptionsWith(exception({ expires: '2026-12-12' })));
  assert.equal(result.status, 'violation');
  assert.ok(result.lines.some((line) => line.endsWith('(exception expired 2026-12-12)')));
});

test('an exception that expires today still applies', () => {
  const result = evaluate('pnpm', pnpmReport(viteHigh), 1, exceptionsWith(exception({ expires: TODAY })));
  assert.equal(result.status, 'clean');
});

test('an unused exception is reported for removal', () => {
  const result = evaluate('pnpm', pnpmReport(), 0, exceptionsWith(exception()));
  assert.equal(result.status, 'clean');
  assert.ok(result.lines.includes('::warning::unused advisory exception GHSA-fix0-test-0001 for vite; remove it'));
});

test('an expired exception that matches nothing is reported for removal', () => {
  const result = evaluate('pnpm', pnpmReport(), 0, exceptionsWith(exception({ expires: '2026-12-01' })));
  assert.ok(result.lines.includes('::warning::unused advisory exception GHSA-fix0-test-0001 for vite; remove it'));
});

test('an expired exception that matches is not also reported as unused', () => {
  const result = evaluate('pnpm', pnpmReport(viteHigh), 1, exceptionsWith(exception({ expires: '2026-12-01' })));
  assert.ok(!result.lines.some((line) => line.includes('unused advisory exception')));
});

test('cargo vulnerability fails with the RustSec identifier and crate', () => {
  const result = evaluate('cargo', cargoReport({ list: [tokioVulnerability] }), 1);
  assert.equal(result.status, 'violation');
  assert.ok(result.lines.includes('::error::cargo advisory RUSTSEC-2099-0001 tokio@1.48.0 [no CVSS] fixture vulnerability'));
});

test('cargo informational warnings are listed but do not fail', () => {
  const report = cargoReport({ warnings: { unmaintained: [unmaintainedWarning], yanked: [yankedWarning] } });
  const result = evaluate('cargo', report, 0);
  assert.equal(result.status, 'clean');
  assert.ok(result.lines.some((line) => line.startsWith('notice: below threshold: RUSTSEC-2099-0002 gtk@0.18.2 [unmaintained]')));
  assert.ok(result.lines.some((line) => line.startsWith('notice: below threshold: yanked foo@0.1.0 [yanked]')));
});

test('cargo exception applies only to the cargo ecosystem', () => {
  const cargoException = exception({ ecosystem: 'cargo', id: 'RUSTSEC-2099-0001', package: 'tokio' });
  const exceptions = exceptionsWith(cargoException);
  assert.equal(evaluate('cargo', cargoReport({ list: [tokioVulnerability] }), 1, exceptions).status, 'clean');
  const pnpmResult = evaluate('pnpm', pnpmReport(), 0, exceptions);
  assert.ok(!pnpmResult.lines.some((line) => line.includes('unused advisory exception')));
});

test('cargo report without a vulnerabilities list is unavailable', () => {
  const report = JSON.parse(cargoReport());
  delete report.vulnerabilities.list;
  assert.equal(evaluate('cargo', JSON.stringify(report), 0).status, 'unavailable');
});

test('a truncated vulnerability list cannot mark a Cargo report clean', () => {
  const report = JSON.parse(cargoReport({ list: [tokioVulnerability] }));
  report.vulnerabilities.list = [];
  assert.equal(evaluate('cargo', JSON.stringify(report), 0).status, 'unavailable');
});

test('invalid exception entries are rejected', () => {
  const cases = [
    [exception({ id: 'CVE-2026-0001' }), /id is not a GHSA identifier/],
    [exception({ ecosystem: 'cargo' }), /id is not a RUSTSEC identifier/],
    [exception({ reason: ' ' }), /reason is required/],
    [exception({ issue: undefined }), /issue is required/],
    [exception({ expires: '2027-1-31' }), /expires must be a YYYY-MM-DD date/],
    [exception({ expires: '2027-02-30' }), /expires must be a YYYY-MM-DD date/],
    [exception({ expires: '2027-03-14' }), /more than 90 days away/],
    [exception({ ecosystem: 'npm' }), /ecosystem must be pnpm or cargo/],
  ];
  for (const [entry, message] of cases) {
    assert.throws(() => exceptionsWith(entry), message);
  }
  assert.throws(() => parseExceptions('{', TODAY), /not valid JSON/);
  assert.throws(() => parseExceptions('{}', TODAY), /exceptions array/);
});

test('the committed exception file is valid', async () => {
  const source = await readFile(new URL('../.github/advisory-exceptions.json', import.meta.url), 'utf8');
  assert.doesNotThrow(() => parseExceptions(source, new Date().toISOString().slice(0, 10)));
});

test('CLI exit codes separate clean, violation and unavailable', async () => {
  const run = promisify(execFile);
  const dir = await mkdtemp(path.join(os.tmpdir(), 'transnovel-advisories-'));
  try {
    const exceptionsPath = path.join(dir, 'exceptions.json');
    await writeFile(exceptionsPath, '{"exceptions": []}');
    const cases = [
      ['clean.json', pnpmReport(), '0', 0, 'pnpm advisory result: clean'],
      ['violation.json', pnpmReport(viteHigh), '1', 1, 'pnpm advisory result: violation'],
      ['error.json', '{"error":{"code":"ERR_PNPM_AUDIT_BAD_RESPONSE","message":"503"}}', '1', 2, 'unavailable'],
      ['missing.json', null, '1', 2, 'unavailable'],
    ];
    for (const [name, source, toolExit, expectedExit, expectedOutput] of cases) {
      const reportPath = path.join(dir, name);
      if (source !== null) await writeFile(reportPath, source);
      const outcome = await run(process.execPath, [scriptPath, 'pnpm', reportPath, toolExit, exceptionsPath]).then(
        ({ stdout }) => ({ code: 0, stdout }),
        (error) => ({ code: error.code, stdout: error.stdout }),
      );
      assert.equal(outcome.code, expectedExit, name);
      assert.match(outcome.stdout, new RegExp(expectedOutput), name);
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
