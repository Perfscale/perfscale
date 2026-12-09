import * as yaml from "js-yaml"

/** A single stage in a ramping-vus load profile. */
export interface Stage {
  /** k6 duration string, e.g. "30s", "1m". */
  duration: string
  /** Target VU count at the end of this stage. */
  target: number
}

/** A k6 load configuration preset. */
export interface Configuration {
  id: string
  name: string
  description: string
  /** Fallback VUs when no staged profile is defined. */
  vus: number
  /** Fallback duration when no staged profile is defined. */
  duration: string
  /** Tags for categorisation. */
  tags?: string[]
  /** If true, this is a built-in system preset that cannot be deleted. */
  builtin?: boolean
  /** Raw user-edited YAML; when set it wins over the structured fields. */
  rawYaml?: string
  /**
   * Top-level `import:` of the YAML document — a base config this one
   * extends (path/URL string or { git, ref, file }). Copied out of the YAML
   * so the BFF can validate import-only configs and flatten the chain when
   * a run resolves this configuration.
   */
  import?: string | { git: string; ref: string; file: string }

  // ── Structured load profile (new) ─────────────────────────────────────────
  /** Ramp-up phases: VUs increase toward each stage's `target`. */
  rampUpStages?: Stage[]
  /** How long to hold at peak VUs between ramp-up and ramp-down. */
  steadyDuration?: string
  /** Ramp-down phases: VUs decrease toward each stage's `target`. */
  rampDownStages?: Stage[]

  // ── Legacy flat stages (kept for backward compat) ─────────────────────────
  /** @deprecated Use rampUpStages + steadyDuration + rampDownStages */
  stages?: Stage[]
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/**
 * Build the flat k6 `stages` array from the structured profile fields.
 * peakVUs is used for steady-state target when there are no ramp-up stages.
 */
export function buildFlatStages(
  rampUpStages: Stage[],
  steadyDuration: string,
  peakVUs: number,
  rampDownStages: Stage[],
): Stage[] {
  const flat: Stage[] = []

  for (const s of rampUpStages) flat.push(s)

  const peak =
    rampUpStages.length > 0
      ? rampUpStages[rampUpStages.length - 1].target
      : peakVUs

  if (steadyDuration.trim()) {
    flat.push({ duration: steadyDuration.trim(), target: peak })
  }

  for (const s of rampDownStages) flat.push(s)

  return flat
}

// ---------------------------------------------------------------------------
// Built-in presets (hardcoded in the BFF — cannot be changed from the UI)
// ---------------------------------------------------------------------------

export const BUILTIN_CONFIGURATIONS: Configuration[] = [
  {
    id:          "debug",
    name:        "Debug",
    description: "1 VU · 1 minute — safe for development",
    vus:         1,
    duration:    "1m",
    builtin:     true,
  },
  {
    id:          "smoke",
    name:        "Smoke",
    description: "5 VUs · 30 seconds — quick sanity check",
    vus:         5,
    duration:    "30s",
    builtin:     true,
  },
  {
    id:          "load",
    name:        "Load",
    description: "10 VUs · 5 minutes — baseline load test",
    vus:         10,
    duration:    "5m",
    builtin:     true,
  },
  {
    id:          "stress",
    name:        "Stress",
    description: "50 VUs · 5 minutes — high load stress",
    vus:         50,
    duration:    "5m",
    builtin:     true,
  },
  {
    id:          "spike",
    name:        "Spike",
    description: "100 VUs · 1 minute — sudden spike",
    vus:         100,
    duration:    "1m",
    builtin:     true,
  },
  {
    id:          "soak",
    name:        "Soak",
    description: "10 VUs · 30 minutes — extended endurance",
    vus:         10,
    duration:    "30m",
    builtin:     true,
  },
]

// ---------------------------------------------------------------------------
// Custom configurations (persisted in localStorage)
// ---------------------------------------------------------------------------

const LS_KEY = "perfscale_custom_configurations"

export function loadCustomConfigurations(): Configuration[] {
  if (typeof window === "undefined") return []
  try {
    const raw = localStorage.getItem(LS_KEY)
    if (!raw) return []
    return JSON.parse(raw) as Configuration[]
  } catch {
    return []
  }
}

export function saveCustomConfigurations(configs: Configuration[]): void {
  if (typeof window === "undefined") return
  localStorage.setItem(LS_KEY, JSON.stringify(configs))
}

/** Drop the local copy after it has been migrated to the workspace. */
export function clearCustomConfigurations(): void {
  if (typeof window === "undefined") return
  localStorage.removeItem(LS_KEY)
}

/** Returns the `configuration` string to pass to the BFF for a given config. */
export function configurationPayload(config: Configuration): string {
  if (config.builtin) {
    // Built-in preset — the BFF resolves by ID
    return config.id
  }

  // Workspace configurations (server uuids) resolve on the BFF, which also
  // strips UI metadata down to the load shape. Only legacy local ids
  // ("custom-…", not yet migrated) still need the inline-JSON path below.
  if (!config.id.startsWith("custom-")) {
    return config.id
  }

  // Raw user-edited YAML wins over the structured fields when it parses to a
  // plain object; otherwise fall through to the structured logic below.
  if (typeof config.rawYaml === "string" && config.rawYaml.trim() !== "") {
    try {
      const parsed = yaml.load(config.rawYaml)
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        const obj = parsed as Record<string, unknown>
        // Arrival-rate profiles are mutually exclusive with the fixed and
        // staged shapes — serialize just the arrival block (native engine
        // only; the BFF rejects it on the k6 path).
        if (
          obj.arrival != null &&
          typeof obj.arrival === "object" &&
          !Array.isArray(obj.arrival) &&
          Object.keys(obj.arrival).length > 0
        ) {
          // Run instrumentation (report during-run streaming, gpu metrics)
          // is orthogonal to the load profile — carry it alongside arrival.
          const arrival: Record<string, unknown> = { arrival: obj.arrival }
          if (obj.report != null) arrival.report = obj.report
          if (obj.gpu != null) arrival.gpu = obj.gpu
          return JSON.stringify(arrival)
        }
        // k6 rejects `duration` + `stages` set together, so a staged payload
        // must never carry the duration shortcut.
        if (Array.isArray(obj.stages) && obj.stages.length > 0) {
          const staged = { ...obj };
          delete staged.duration;
          return JSON.stringify(staged);
        }
        // The BFF only honors payloads with vus/duration/stages/arrival — a
        // mapping without any of them would be silently ignored at run time.
        if (obj.vus != null || obj.duration != null) {
          return JSON.stringify(obj)
        }
      }
    } catch {
      // invalid YAML — ignore and use the structured fields
    }
  }

  // Structured load profile: ramp-up / steady / ramp-down
  if (config.rampUpStages?.length || config.rampDownStages?.length || config.steadyDuration) {
    const stages = buildFlatStages(
      config.rampUpStages ?? [],
      config.steadyDuration ?? "",
      config.vus,
      config.rampDownStages ?? [],
    )
    if (stages.length > 0) return JSON.stringify({ stages })
  }

  // Legacy flat stages (backward compat)
  if (config.stages?.length) {
    return JSON.stringify({ stages: config.stages })
  }

  // Simple custom preset — encode vus/duration inline so the BFF can parse it
  return JSON.stringify({ vus: config.vus, duration: config.duration })
}

// ---------------------------------------------------------------------------
// Combined list (built-ins first, then custom)
// ---------------------------------------------------------------------------

/** All configurations: built-in presets.  Custom ones must be loaded client-side. */
export const ALL_CONFIGURATIONS: Configuration[] = BUILTIN_CONFIGURATIONS

/** @deprecated Use BUILTIN_CONFIGURATIONS */
export const BASE_CONFIGURATIONS = BUILTIN_CONFIGURATIONS
/** @deprecated Use BUILTIN_CONFIGURATIONS */
export const DEMO_CONFIGURATIONS: Configuration[] = []
