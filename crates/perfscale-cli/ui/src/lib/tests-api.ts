export interface LocalTest {
  id: string;
  name: string;
  type: "native" | "k6" | "jmeter" | "locust";
  updated_at: string;
  code: string;
  config: Record<string, unknown>;
}

export async function listTests(): Promise<LocalTest[]> {
  const response = await fetch("api/v1/tests");
  if (!response.ok) throw new Error(`Failed to load tests (${response.status})`);
  return ((await response.json()) as { tests: LocalTest[] }).tests;
}

export async function saveTest(test: LocalTest): Promise<LocalTest> {
  const creating = test.id === "";
  const response = await fetch(creating ? "api/v1/tests" : `api/v1/tests/${test.id}`, {
    method: creating ? "POST" : "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(test),
  });
  if (!response.ok) throw new Error(`Failed to save test (${response.status})`);
  return (await response.json()) as LocalTest;
}

export async function runTest(id: string, config?: Record<string, unknown>): Promise<void> {
  const response = await fetch(`api/v1/tests/${id}/run`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ config: config ?? {} }),
  });
  if (!response.ok) throw new Error(`Failed to start test (${response.status})`);
}

export async function deleteTest(id: string): Promise<void> {
  const response = await fetch(`api/v1/tests/${id}`, { method: "DELETE" });
  if (!response.ok) throw new Error(`Failed to delete test (${response.status})`);
}
