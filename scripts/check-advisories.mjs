import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// Severity threshold and exception policy: docs/dependency-advisories.md.
const PNPM_SEVERITIES = ['info', 'low', 'moderate', 'high', 'critical'];
const PNPM_FAILING_SEVERITIES = new Set(['high', 'critical']);
const ECOSYSTEMS = new Set(['pnpm', 'cargo']);
const ID_PATTERNS = {
  pnpm: /^GHSA-[0-9a-z]{4}-[0-9a-z]{4}-[0-9a-z]{4}$/,
  cargo: /^RUSTSEC-\d{4}-\d{4}$/,
};
const DATE_PATTERN = /^\d{4}-\d{2}-\d{2}$/;
const MAX_EXCEPTION_DAYS = 90;
const DAY_MS = 24 * 60 * 60 * 1000;

export const EXIT_CODES = { clean: 0, violation: 1, unavailable: 2 };

class UnavailableError extends Error {}

function isObject(value) {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function requireString(value, field) {
  if (typeof value !== 'string' || value.trim() === '') {
    throw new UnavailableError(`report field ${field} is missing or empty`);
  }
  return value;
}

function parsePnpmReport(report) {
  if (isObject(report.error)) {
    const { code, message } = report.error;
    throw new UnavailableError(`pnpm audit lookup failed: ${code ?? 'unknown code'}: ${message ?? ''}`.trim());
  }
  if (!isObject(report.advisories) || !isObject(report.metadata)) {
    throw new UnavailableError('pnpm audit report has no advisories or metadata object');
  }
  const total = report.metadata.totalDependencies;
  if (!Number.isInteger(total) || total <= 0) {
    throw new UnavailableError('pnpm audit report scanned no dependencies');
  }

  const findings = Object.entries(report.advisories).map(([key, advisory]) => {
    if (!isObject(advisory)) {
      throw new UnavailableError(`advisory ${key} is not an object`);
    }
    const severity = requireString(advisory.severity, `advisories.${key}.severity`);
    if (!PNPM_SEVERITIES.includes(severity)) {
      throw new UnavailableError(`advisory ${key} has unknown severity ${severity}`);
    }
    if (!Array.isArray(advisory.findings) || advisory.findings.length === 0) {
      throw new UnavailableError(`advisory ${key} has no findings`);
    }
    return {
      id: requireString(advisory.github_advisory_id, `advisories.${key}.github_advisory_id`),
      packageName: requireString(advisory.module_name, `advisories.${key}.module_name`),
      versions: advisory.findings.map((finding) => requireString(finding.version, `advisories.${key}.findings.version`)),
      severity,
      title: advisory.title ?? '',
      failing: PNPM_FAILING_SEVERITIES.has(severity),
    };
  });

  const summary = report.metadata.vulnerabilities;
  for (const severity of PNPM_SEVERITIES) {
    const count = summary?.[severity];
    const reported = findings.filter((item) => item.severity === severity).length;
    if (count !== reported) {
      throw new UnavailableError(`pnpm audit ${severity} summary does not match the report`);
    }
  }
  return { dependencyCount: total, findings };
}

function parseCargoReport(report) {
  if (!isObject(report.database) || !isObject(report.lockfile) || !isObject(report.vulnerabilities)) {
    throw new UnavailableError('cargo audit report has no database, lockfile or vulnerabilities object');
  }
  const total = report.lockfile['dependency-count'];
  if (!Number.isInteger(total) || total <= 0) {
    throw new UnavailableError('cargo audit report scanned no dependencies');
  }
  if (!Array.isArray(report.vulnerabilities.list)) {
    throw new UnavailableError('cargo audit report has no vulnerabilities.list array');
  }

  const { count, found, list } = report.vulnerabilities;
  if (count !== list.length || found !== (list.length > 0)) {
    throw new UnavailableError('cargo audit vulnerability count does not match the report');
  }

  const toFinding = (entry, where, failing) => {
    if (!isObject(entry) || !isObject(entry.advisory) || !isObject(entry.package)) {
      throw new UnavailableError(`${where} entry has no advisory or package object`);
    }
    const cvss = entry.advisory.cvss;
    return {
      id: requireString(entry.advisory.id, `${where}.advisory.id`),
      packageName: requireString(entry.package.name, `${where}.package.name`),
      versions: [requireString(entry.package.version, `${where}.package.version`)],
      severity: typeof cvss === 'string' && cvss !== '' ? cvss : 'no CVSS',
      title: entry.advisory.title ?? '',
      failing,
    };
  };

  const findings = list.map((entry) => toFinding(entry, 'vulnerabilities.list', true));
  const warnings = report.warnings ?? {};
  if (!isObject(warnings)) {
    throw new UnavailableError('cargo audit report warnings is not an object');
  }
  for (const [kind, entries] of Object.entries(warnings)) {
    if (!Array.isArray(entries)) {
      throw new UnavailableError(`cargo audit warnings.${kind} is not an array`);
    }
    for (const entry of entries) {
      // Yanked-crate warnings carry no advisory, so the warning kind stands in for its identifier.
      const withAdvisory = isObject(entry) && entry.advisory == null ? { ...entry, advisory: { id: kind } } : entry;
      findings.push({ ...toFinding(withAdvisory, `warnings.${kind}`, false), severity: kind });
    }
  }

  return { dependencyCount: total, findings };
}

export function parseExceptions(source, today) {
  let parsed;
  try {
    parsed = JSON.parse(source);
  } catch (error) {
    throw new Error(`advisory exceptions are not valid JSON: ${error.message}`);
  }
  if (!isObject(parsed) || !Array.isArray(parsed.exceptions)) {
    throw new Error('advisory exceptions must be an object with an exceptions array');
  }
  const todayMs = Date.parse(`${today}T00:00:00Z`);
  return parsed.exceptions.map((entry, index) => {
    const where = `exceptions[${index}]`;
    if (!isObject(entry)) throw new Error(`${where} is not an object`);
    const { ecosystem, id, package: packageName, reason, issue, expires } = entry;
    if (!ECOSYSTEMS.has(ecosystem)) throw new Error(`${where}.ecosystem must be pnpm or cargo`);
    if (typeof id !== 'string' || !ID_PATTERNS[ecosystem].test(id)) {
      throw new Error(`${where}.id is not a ${ecosystem === 'pnpm' ? 'GHSA' : 'RUSTSEC'} identifier`);
    }
    for (const [field, value] of [['package', packageName], ['reason', reason], ['issue', issue]]) {
      if (typeof value !== 'string' || value.trim() === '') throw new Error(`${where}.${field} is required`);
    }
    const expiresMs = DATE_PATTERN.test(expires ?? '') ? Date.parse(`${expires}T00:00:00Z`) : NaN;
    if (Number.isNaN(expiresMs) || new Date(expiresMs).toISOString().slice(0, 10) !== expires) {
      throw new Error(`${where}.expires must be a YYYY-MM-DD date`);
    }
    if (expiresMs - todayMs > MAX_EXCEPTION_DAYS * DAY_MS) {
      throw new Error(`${where}.expires is more than ${MAX_EXCEPTION_DAYS} days away`);
    }
    return { ecosystem, id, packageName, reason, issue, expires, expired: expiresMs < todayMs };
  });
}

function describe(finding) {
  const versions = [...new Set(finding.versions)].join(', ');
  return `${finding.id} ${finding.packageName}@${versions} [${finding.severity}] ${finding.title}`.trim();
}

export function evaluateAdvisories({ ecosystem, reportSource, toolExitCode, exceptions }) {
  if (!ECOSYSTEMS.has(ecosystem)) {
    throw new Error(`Unknown ecosystem: ${ecosystem}`);
  }

  let parsed;
  try {
    let report;
    try {
      report = JSON.parse(reportSource);
    } catch (error) {
      throw new UnavailableError(`audit report is not valid JSON: ${error.message}`);
    }
    if (!isObject(report)) throw new UnavailableError('audit report is not a JSON object');
    parsed = ecosystem === 'pnpm' ? parsePnpmReport(report) : parseCargoReport(report);
    // pnpm audit exits 1 for an advisory of any severity; cargo audit exits 1 only for vulnerabilities.
    const explainsExit = parsed.findings.some((finding) => ecosystem === 'pnpm' || finding.failing);
    if (toolExitCode !== 0 && toolExitCode !== 1) {
      throw new UnavailableError(`audit tool exited abnormally with ${toolExitCode}`);
    }
    if (toolExitCode === 1 && !explainsExit) {
      throw new UnavailableError(`audit tool exited with ${toolExitCode} but reported no advisories`);
    }
  } catch (error) {
    if (!(error instanceof UnavailableError)) throw error;
    return { status: 'unavailable', lines: [`::error::${ecosystem} advisory lookup unavailable: ${error.message}`] };
  }

  const lines = [`${ecosystem}: scanned ${parsed.dependencyCount} dependencies; advisories found: ${parsed.findings.length}`];
  const relevant = exceptions.filter((exception) => exception.ecosystem === ecosystem);
  const matched = new Set();
  let failures = 0;

  for (const finding of parsed.findings) {
    if (!finding.failing) {
      lines.push(`notice: below threshold: ${describe(finding)}`);
      continue;
    }
    const exception = relevant.find(
      (candidate) => candidate.id === finding.id && candidate.packageName === finding.packageName,
    );
    if (exception) matched.add(exception);
    if (exception && !exception.expired) {
      lines.push(`notice: excepted until ${exception.expires} (${exception.issue}): ${describe(finding)}`);
      continue;
    }
    failures += 1;
    const suffix = exception ? ` (exception expired ${exception.expires})` : '';
    lines.push(`::error::${ecosystem} advisory ${describe(finding)}${suffix}`);
  }

  for (const exception of relevant) {
    if (!matched.has(exception)) {
      lines.push(`::warning::unused advisory exception ${exception.id} for ${exception.packageName}; remove it`);
    }
  }

  return { status: failures > 0 ? 'violation' : 'clean', lines };
}

async function main(argv) {
  if (argv.length < 3 || argv.length > 4) {
    throw new Error(
      'Usage: node scripts/check-advisories.mjs <pnpm|cargo> <report-json> <tool-exit-code> [exceptions-json]',
    );
  }
  const [ecosystem, reportPath, exitCodeArg, exceptionsArg] = argv;
  const toolExitCode = Number.parseInt(exitCodeArg, 10);
  if (!Number.isInteger(toolExitCode) || String(toolExitCode) !== exitCodeArg) {
    throw new Error(`Invalid tool exit code: ${exitCodeArg}`);
  }
  const scriptDir = path.dirname(fileURLToPath(import.meta.url));
  const exceptionsPath = exceptionsArg ?? path.join(scriptDir, '..', '.github', 'advisory-exceptions.json');
  const today = new Date().toISOString().slice(0, 10);
  const exceptions = parseExceptions(await readFile(exceptionsPath, 'utf8'), today);

  let reportSource = '';
  try {
    reportSource = await readFile(reportPath, 'utf8');
  } catch (error) {
    console.error(`cannot read ${reportPath}: ${error.message}`);
  }

  const result = evaluateAdvisories({ ecosystem, reportSource, toolExitCode, exceptions });
  for (const line of result.lines) console.log(line);
  console.log(`${ecosystem} advisory result: ${result.status}`);
  process.exitCode = EXIT_CODES[result.status];
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : '';
if (invokedPath === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = EXIT_CODES.unavailable;
  });
}
