"use client";

import { useState } from "react";
import { Card } from "@/components/ui/card";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  Plus,
  Upload,
  Eye,
  EyeOff,
  MoreVertical,
  Trash2,
  Edit,
  Copy,
  Check,
} from "lucide-react";
import { Label } from "@/components/ui/label";
import {
  createEnvVar,
  updateEnvVar,
  deleteEnvVar,
} from "@/lib/config-api";
import type { EnvVar } from "@/lib/config-api";

type EnvVisibility = "visible" | "masked" | "hidden";

interface EditState {
  id: string;
  key: string;
  value: string;
  visibility: EnvVisibility;
}

export function EnvVariablesSection({
  initialEnvVars,
}: {
  initialEnvVars: EnvVar[];
}) {
  const [envVars, setEnvVars] = useState<EnvVar[]>(initialEnvVars);
  const [isAddDialogOpen, setIsAddDialogOpen] = useState(false);
  const [isImportDialogOpen, setIsImportDialogOpen] = useState(false);
  const [isEditDialogOpen, setIsEditDialogOpen] = useState(false);
  const [editState, setEditState] = useState<EditState | null>(null);
  const [newKey, setNewKey] = useState("");
  const [newValue, setNewValue] = useState("");
  const [newVisibility, setNewVisibility] = useState<EnvVisibility>("visible");
  const [importContent, setImportContent] = useState("");
  const [copiedId, setCopiedId] = useState<string | null>(null);

  async function addEnvVariable() {
    if (!newKey.trim()) return;
    const result = await createEnvVar({
      key: newKey.trim(),
      value: newValue,
      visibility: newVisibility,
    });
    if (result) {
      setEnvVars((prev) => [...prev, result]);
      setNewKey("");
      setNewValue("");
      setNewVisibility("visible");
      setIsAddDialogOpen(false);
    }
  }

  async function importFromFile() {
    const lines = importContent.split("\n");
    for (const line of lines) {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith("#")) continue;
      const [key, ...valueParts] = trimmed.split("=");
      if (!key || valueParts.length === 0) continue;
      const value = valueParts
        .join("=")
        .trim()
        .replace(/^["']|["']$/g, "");
      const result = await createEnvVar({ key: key.trim(), value, visibility: "visible" });
      if (result) setEnvVars((prev) => [...prev, result]);
    }
    setImportContent("");
    setIsImportDialogOpen(false);
  }

  async function removeEnvVariable(id: string) {
    await deleteEnvVar(id);
    setEnvVars((prev) => prev.filter((e) => e.id !== id));
  }

  function openEdit(ev: EnvVar) {
    setEditState({
      id: ev.id,
      key: ev.key,
      value: ev.value,
      visibility: ev.visibility,
    });
    setIsEditDialogOpen(true);
  }

  async function commitEdit() {
    if (!editState) return;
    const result = await updateEnvVar(editState.id, {
      key: editState.key,
      value: editState.value,
      visibility: editState.visibility,
    });
    if (result) {
      setEnvVars((prev) => prev.map((e) => (e.id === result.id ? result : e)));
    }
    setIsEditDialogOpen(false);
    setEditState(null);
  }

  async function copyValue(id: string, value: string) {
    await navigator.clipboard.writeText(value);
    setCopiedId(id);
    setTimeout(() => setCopiedId(null), 1500);
  }

  function getDisplayValue(ev: EnvVar) {
    if (ev.visibility === "hidden") return "••••••••";
    if (ev.visibility === "masked") return "••••••••" + ev.value.slice(-4);
    return ev.value;
  }

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <div>
          <h2 className="text-2xl font-bold">Environment Variables</h2>
          <p className="text-sm text-muted-foreground">
            Global variables injected into all test runs
          </p>
        </div>
        <div className="flex gap-2">
          {/* Import */}
          <Dialog open={isImportDialogOpen} onOpenChange={setIsImportDialogOpen}>
            <DialogTrigger asChild>
              <Button variant="outline" className="gap-2">
                <Upload className="h-4 w-4" />
                Import from file
              </Button>
            </DialogTrigger>
            <DialogContent>
              <DialogHeader>
                <DialogTitle>Import environment variables</DialogTitle>
                <DialogDescription>
                  Paste your .env file content. Each line should be KEY=value
                </DialogDescription>
              </DialogHeader>
              <div className="space-y-4">
                <div>
                  <Label htmlFor="env-content">Environment variables</Label>
                  <textarea
                    id="env-content"
                    value={importContent}
                    onChange={(e) => setImportContent(e.target.value)}
                    placeholder={`API_BASE_URL=https://api.example.com\nAPI_KEY=your_key_here`}
                    className="w-full h-48 px-3 py-2 border border-border rounded-md bg-background font-mono text-sm resize-none focus:outline-none focus:ring-2 focus:ring-primary"
                  />
                </div>
                <div className="flex justify-end gap-2">
                  <Button variant="outline" onClick={() => setIsImportDialogOpen(false)}>Cancel</Button>
                  <Button onClick={() => { void importFromFile() }}>Import</Button>
                </div>
              </div>
            </DialogContent>
          </Dialog>

          {/* Add */}
          <Dialog open={isAddDialogOpen} onOpenChange={setIsAddDialogOpen}>
            <DialogTrigger asChild>
              <Button className="gap-2">
                <Plus className="h-4 w-4" />
                Add variable
              </Button>
            </DialogTrigger>
            <DialogContent>
              <DialogHeader>
                <DialogTitle>Add environment variable</DialogTitle>
                <DialogDescription>
                  Add a new global environment variable for your load tests
                </DialogDescription>
              </DialogHeader>
              <div className="space-y-4">
                <div>
                  <Label htmlFor="key">Key</Label>
                  <Input id="key" value={newKey} onChange={(e) => setNewKey(e.target.value)} placeholder="API_BASE_URL" className="font-mono" />
                </div>
                <div>
                  <Label htmlFor="value">Value</Label>
                  <Input id="value" value={newValue} onChange={(e) => setNewValue(e.target.value)} placeholder="https://api.example.com" className="font-mono" />
                </div>
                <div>
                  <Label htmlFor="visibility">Visibility</Label>
                  <Select value={newVisibility} onValueChange={(v) => setNewVisibility(v as EnvVisibility)}>
                    <SelectTrigger id="visibility"><SelectValue /></SelectTrigger>
                    <SelectContent>
                      <SelectItem value="visible">Visible</SelectItem>
                      <SelectItem value="masked">Masked</SelectItem>
                      <SelectItem value="hidden">Hidden</SelectItem>
                    </SelectContent>
                  </Select>
                  <p className="text-xs text-muted-foreground mt-1">
                    {newVisibility === "visible" && "Value will be fully visible"}
                    {newVisibility === "masked"  && "Value will be partially masked (last 4 chars)"}
                    {newVisibility === "hidden"  && "Value will be completely hidden"}
                  </p>
                </div>
                <div className="flex justify-end gap-2">
                  <Button variant="outline" onClick={() => setIsAddDialogOpen(false)}>Cancel</Button>
                  <Button onClick={() => { void addEnvVariable() }} disabled={!newKey.trim()}>Add variable</Button>
                </div>
              </div>
            </DialogContent>
          </Dialog>
        </div>
      </div>

      {/* Edit dialog */}
      <Dialog open={isEditDialogOpen} onOpenChange={(open) => { if (!open) { setIsEditDialogOpen(false); setEditState(null) } }}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Edit environment variable</DialogTitle>
          </DialogHeader>
          {editState && (
            <div className="space-y-4">
              <div>
                <Label>Key</Label>
                <Input value={editState.key} onChange={(e) => setEditState({ ...editState, key: e.target.value })} className="font-mono" />
              </div>
              <div>
                <Label>Value</Label>
                <Input value={editState.value} onChange={(e) => setEditState({ ...editState, value: e.target.value })} className="font-mono" />
              </div>
              <div>
                <Label>Visibility</Label>
                <Select value={editState.visibility} onValueChange={(v) => setEditState({ ...editState, visibility: v as EnvVisibility })}>
                  <SelectTrigger><SelectValue /></SelectTrigger>
                  <SelectContent>
                    <SelectItem value="visible">Visible</SelectItem>
                    <SelectItem value="masked">Masked</SelectItem>
                    <SelectItem value="hidden">Hidden</SelectItem>
                  </SelectContent>
                </Select>
              </div>
              <div className="flex justify-end gap-2">
                <Button variant="outline" onClick={() => { setIsEditDialogOpen(false); setEditState(null) }}>Cancel</Button>
                <Button onClick={() => { void commitEdit() }}>Save</Button>
              </div>
            </div>
          )}
        </DialogContent>
      </Dialog>

      <Card className="p-6">
        <div className="rounded-lg border border-border overflow-hidden">
          <table className="w-full">
            <thead className="bg-muted/50 border-b border-border">
              <tr>
                <th className="text-left text-xs font-medium text-muted-foreground uppercase tracking-wider px-4 py-3 w-1/4">Key</th>
                <th className="text-left text-xs font-medium text-muted-foreground uppercase tracking-wider px-4 py-3">Value</th>
                <th className="text-left text-xs font-medium text-muted-foreground uppercase tracking-wider px-4 py-3 w-32">Visibility</th>
                <th className="text-right text-xs font-medium text-muted-foreground uppercase tracking-wider px-4 py-3 w-20">Actions</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border">
              {envVars.length > 0 ? (
                envVars.map((ev) => (
                  <tr key={ev.id} className="hover:bg-muted/30 transition-colors">
                    <td className="px-4 py-3 text-sm font-mono font-semibold">{ev.key}</td>
                    <td className="px-4 py-3 text-sm font-mono">
                      <div className="flex items-center gap-2">
                        <span className="flex-1">{getDisplayValue(ev)}</span>
                        {ev.visibility !== "hidden" && (
                          <Button
                            variant="ghost"
                            size="icon"
                            className="h-6 w-6 shrink-0"
                            onClick={() => { void copyValue(ev.id, ev.value) }}
                          >
                            {copiedId === ev.id
                              ? <Check className="h-3 w-3 text-green-500" />
                              : <Copy className="h-3 w-3" />
                            }
                          </Button>
                        )}
                      </div>
                    </td>
                    <td className="px-4 py-3 text-sm">
                      <span className="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
                        {ev.visibility === "visible"
                          ? <Eye className="h-3 w-3" />
                          : <EyeOff className="h-3 w-3" />
                        }
                        {ev.visibility}
                      </span>
                    </td>
                    <td className="px-4 py-3 text-right">
                      <DropdownMenu>
                        <DropdownMenuTrigger asChild>
                          <Button variant="ghost" size="icon" className="h-8 w-8">
                            <MoreVertical className="h-4 w-4" />
                          </Button>
                        </DropdownMenuTrigger>
                        <DropdownMenuContent align="end">
                          <DropdownMenuItem onClick={() => openEdit(ev)}>
                            <Edit className="h-4 w-4 mr-2" />
                            Edit
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            className="text-destructive"
                            onClick={() => { void removeEnvVariable(ev.id) }}
                          >
                            <Trash2 className="h-4 w-4 mr-2" />
                            Delete
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
                    </td>
                  </tr>
                ))
              ) : (
                <tr>
                  <td colSpan={4} className="px-4 py-12 text-center text-muted-foreground">
                    No environment variables configured. Add your first variable to get started.
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </Card>
    </div>
  );
}
