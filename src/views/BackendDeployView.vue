<script setup lang="ts">
/** 后端部署：中转/替换/回滚、打包预览、项目配置与发布历史 */
import { computed, nextTick, onMounted, reactive, ref, watch } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { api } from "../api";
import { backendDeployTask } from "../composables/useTask";
import TaskLogPanel from "../components/TaskLogPanel.vue";
import type {
  AppConfig,
  BackupMode,
  BackendGroup,
  BackendProject,
  CopyMode,
  DeployMode,
  PackTreeNode,
  ProjectPackPreview,
  ReleaseRecord,
  ServerConfig,
} from "../types";
import {
  IIS_START_SCRIPT,
  IIS_STOP_SCRIPT,
  JAVA_START_SCRIPT,
  JAVA_STOP_SCRIPT,
} from "../serviceScriptPresets";

const props = defineProps<{ active?: boolean }>();

// 本地日历日，用作当次部署的默认「改动起始日」
function todayIso() {
  const now = new Date();
  const month = String(now.getMonth() + 1).padStart(2, "0");
  const day = String(now.getDate()).padStart(2, "0");
  return `${now.getFullYear()}-${month}-${day}`;
}

const config = ref<AppConfig | null>(null);
const releases = ref<ReleaseRecord[]>([]);
const activeTab = ref("deploy");

const selectedGroupId = ref("");
const selectedProjectIds = ref<string[]>([]);
const featureName = ref("");
const copyMode = ref<CopyMode>("upload");
const deployMode = ref<DeployMode>("full");
// 控制后端部署备份范围，默认沿用完整备份行为。
const backupMode = ref<BackupMode>("full");
const stagedReleaseName = ref("");
const deployNewerThan = ref<string | null>(todayIso());
const ignoreRuleDraft = ref("");
const whitelistRuleDraft = ref("");

const task = backendDeployTask;

const selectedGroup = computed<BackendGroup | null>(
  () =>
    config.value?.backendGroups.find(
      (group) => group.id === selectedGroupId.value
    ) ?? null
);
const groupOs = computed(() => {
  const group = selectedGroup.value;
  if (!group) return undefined;
  return groupServerIds(group)
    .map((id) => config.value?.servers.find((server) => server.id === id))
    .find((server) => server !== undefined)?.os;
});
const isLinuxGroup = computed(() => groupOs.value === "linux");

// 使用本地时间生成 yyyyMMdd 前缀；computed 保证跨天后自动更新
const datePrefix = computed(() => {
  const now = new Date();
  return `${now.getFullYear()}${String(now.getMonth() + 1).padStart(2, "0")}${String(now.getDate()).padStart(2, "0")}`;
});

const releaseName = computed(() =>
  deployMode.value === "replace"
    ? stagedReleaseName.value.trim()
    : `${datePrefix.value}-${featureName.value.trim()}`
);

// 当前组的待替换发布
const stagedReleases = computed(() =>
  releases.value.filter(
    (record) =>
      record.status === "staged" && record.groupId === selectedGroupId.value
  )
);

onMounted(async () => {
  await reloadPage();
});

watch(
  () => props.active,
  async (active) => {
    if (!active) return;
    task.dismissed.value = true;
    await reloadPage();
  }
);

async function reloadPage() {
  config.value = await api.getConfig();
  deployNewerThan.value = todayIso();
  if (!config.value) return;
  for (const group of config.value.backendGroups) {
    if (!group.serverIds || group.serverIds.length === 0)
      group.serverIds = groupServerIds(group);
  }
  releases.value = await api.getReleases();
  if (!selectedGroupId.value && config.value.backendGroups.length > 0)
    selectGroup(config.value.backendGroups[0].id);
}

function selectGroup(groupId: string) {
  selectedGroupId.value = groupId;
  const group = config.value?.backendGroups.find(
    (item) => item.id === groupId
  );
  if (group) {
    // 切换组时不自动全选，保留空选让用户手动勾选
    selectedProjectIds.value = [];
    copyMode.value = "upload";
  }
  stagedReleaseName.value = "";
}

// 选中某个待替换发布时，自动勾选它包含的项目
function onStagedReleasePicked(name: string) {
  const record = stagedReleases.value.find(
    (item) => item.releaseName === name
  );
  if (record) selectedProjectIds.value = [...record.projectIds];
}

function serverNameById(serverId?: string | null): string {
  if (!serverId) return "无";
  const server = config.value?.servers.find((item) => item.id === serverId);
  return server ? server.name : serverId;
}

// 兼容旧配置：解析组内有效服务器 id 列表
function groupServerIds(group: BackendGroup): string[] {
  if (group.serverIds && group.serverIds.length > 0) return group.serverIds;
  const ids: string[] = [];
  if (group.primaryServerId) ids.push(group.primaryServerId);
  if (group.secondaryServerId) ids.push(group.secondaryServerId);
  return ids;
}

function groupServerDisabled(server: ServerConfig) {
  const group = selectedGroup.value;
  return Boolean(group && groupOs.value && server.os !== groupOs.value && !groupServerIds(group).includes(server.id));
}

function updateGroupServers(ids: string[]) {
  const group = selectedGroup.value;
  if (!group) return;
  group.serverIds = ids;
  group.primaryServerId = null;
  group.secondaryServerId = null;
  if (isLinuxGroup.value) {
    group.copyMode = "upload";
  } else if (groupOs.value === "windows") {
    group.stagingDir ||= "D:\\code\\sites\\devlop";
    group.backupDir ||= "D:\\code\\sites\\backup";
  }
}

function groupServerNames(group: BackendGroup): string {
  const names = groupServerIds(group).map((id) => serverNameById(id));
  return names.length > 0 ? names.join(" → ") : "未配置服务器";
}

const modeDescriptions: Record<DeployMode, string> = {
  full: "校验产物 → 压缩上传中转 → 同步备机 → 备份 → 滚动替换 → 健康检查",
  stage: "校验产物 → 压缩上传中转 → 同步备机（不动线上，稍后再替换）",
  replace: "使用已上传的中转内容：备份 → 滚动替换 → 健康检查",
};

// 开始部署前校验本地是否真有可打包文件，没有文件不允许开始
async function ensureDeployableFiles(): Promise<boolean> {
  // 已通过预览确认过文件，直接按勾选结果判断
  const confirmedIds = Object.keys(previewPaths.value);
  if (confirmedIds.length > 0) {
    const total = selectedProjectIds.value.reduce(
      (sum, id) => sum + (previewPaths.value[id]?.length ?? 0),
      0
    );
    if (total === 0) {
      ElMessage.warning("预览中未勾选任何文件，请重新预览并勾选要部署的文件");
      return false;
    }
    return true;
  }
  try {
    const previews = await api.previewBackendPack(
      selectedGroupId.value,
      selectedProjectIds.value,
      deployNewerThan.value || ""
    );
    const emptyProjects = previews.filter((item) => item.includedCount === 0).map((item) => item.projectName);
    if (emptyProjects.length === previews.length) {
      ElMessage.warning("所选项目没有符合条件的可部署文件，请检查本地产物目录或文件修改时间范围");
      return false;
    }
    if (emptyProjects.length > 0) {
      ElMessage.warning(`以下项目没有可部署文件，将无法开始部署：${emptyProjects.join("、")}`);
      return false;
    }
    return true;
  } catch (error) {
    ElMessage.error(String(error));
    return false;
  }
}

async function startDeploy() {
  if (task.running.value) return;
  if (!selectedGroup.value) return;
  if (selectedProjectIds.value.length === 0) {
    ElMessage.warning("请至少选择一个项目");
    return;
  }
  if (deployMode.value === "replace") {
    if (!stagedReleaseName.value.trim()) {
      ElMessage.warning("请选择或输入要替换的中转发布名称");
      return;
    }
  } else if (!featureName.value.trim()) {
    ElMessage.warning("请填写本次上线的功能名称");
    return;
  }
  // 非「从中转替换」需要本地文件，先校验实际有没有文件
  if (deployMode.value !== "replace" && !(await ensureDeployableFiles())) return;
  const projectNames = selectedGroup.value.projects
    .filter((project) => selectedProjectIds.value.includes(project.id))
    .map((project) => project.name)
    .join("、");
  const modeLabel =
    deployMode.value === "full"
      ? "上传并立即替换"
      : deployMode.value === "stage"
        ? "仅上传到中转"
        : "从中转替换";
  const dateFilterText =
    deployMode.value !== "replace" && deployNewerThan.value
      ? `\n文件范围：只上传 ${deployNewerThan.value} 及之后改过的文件`
      : deployMode.value !== "replace"
        ? "\n文件范围：不按修改时间过滤"
        : "";
  const backupText = deployMode.value === "stage" ? "" : backupMode.value === "overwritten"
    ? "\n仅备份要覆盖的文件，回滚时会保留本次新增文件。"
    : "\n完整备份";
  await ElMessageBox.confirm(
    `方式：${modeLabel}\n发布名称：${releaseName.value}\n项目：${projectNames}\n服务器（按顺序滚动）：${groupServerNames(
      selectedGroup.value
    )}${dateFilterText}${backupText}\n\n确认执行？`,
    "部署确认",
    { type: "warning", confirmButtonText: "执行" }
  );
  try {
    const taskId = await api.startBackendDeploy({
      groupId: selectedGroupId.value,
      projectIds: selectedProjectIds.value,
      releaseName: releaseName.value,
      copyMode: isLinuxGroup.value ? "upload" : copyMode.value,
      mode: deployMode.value,
      backupMode: backupMode.value,
      previewPaths: Object.keys(previewPaths.value).length > 0 ? previewPaths.value : undefined,
      newerThan: deployMode.value === "replace" ? undefined : deployNewerThan.value || "",
    });
    await task.attach(taskId);
  } catch (error) {
    ElMessage.error(String(error));
  }
}

/** 打开指定中转记录的替换确认弹窗，每次重新选择时默认完整备份。 */
function replaceStaged(record: ReleaseRecord) {
  if (task.running.value) return;
  stagedReplaceRecord.value = record;
  stagedReplaceBackupMode.value = "full";
  stagedReplaceDialogVisible.value = true;
}

/** 确认历史中转发布的替换，并按弹窗选择的范围发起部署任务。 */
async function confirmReplaceStaged() {
  const record = stagedReplaceRecord.value;
  if (!record || task.running.value) return;
  stagedReplaceDialogVisible.value = false;
  try {
    const taskId = await api.startBackendDeploy({
      groupId: record.groupId,
      projectIds: record.projectIds,
      releaseName: record.releaseName,
      mode: "replace",
      backupMode: stagedReplaceBackupMode.value,
    });
    activeTab.value = "deploy";
    await task.attach(taskId);
  } catch (error) {
    ElMessage.error(String(error));
  }
}

function openRollbackDialog(record: ReleaseRecord) {
  rollbackRecord.value = record;
  const done = new Set(record.rolledBackProjectIds ?? []);
  const remaining = record.projectIds.filter((projectId) => !done.has(projectId));
  rollbackSelectedIds.value = remaining.length > 0 ? [...remaining] : [...record.projectIds];
  rollbackDialogVisible.value = true;
}

async function confirmRollback() {
  const record = rollbackRecord.value;
  if (!record) return;
  if (rollbackSelectedIds.value.length === 0) {
    ElMessage.warning("请至少选择一个项目");
    return;
  }
  rollbackDialogVisible.value = false;
  try {
    const taskId = await api.startRollback(record.id, [...rollbackSelectedIds.value]);
    activeTab.value = "deploy";
    await task.attach(taskId);
    await refreshReleases();
  } catch (error) {
    ElMessage.error(String(error));
  }
}

function rollbackProjectLabel(projectId: string): string {
  const record = rollbackRecord.value;
  if (!record) return projectId;
  return releaseProjectName(record, projectId);
}

function releaseProjectName(record: ReleaseRecord, projectId: string): string {
  const group = config.value?.backendGroups.find((item) => item.id === record.groupId);
  return group?.projects.find((project) => project.id === projectId)?.name ?? projectId;
}

function releaseProjectLabels(record: ReleaseRecord): string {
  return record.projectIds.map((projectId) => releaseProjectName(record, projectId)).join("、");
}

function isProjectRolledBack(record: ReleaseRecord | null, projectId: string): boolean {
  if (!record) return false;
  return (record.rolledBackProjectIds ?? []).includes(projectId);
}

function selectRollbackProjects(kind: "all" | "remaining") {
  const record = rollbackRecord.value;
  if (!record) return;
  if (kind === "all") rollbackSelectedIds.value = [...record.projectIds];
  else {
    const done = new Set(record.rolledBackProjectIds ?? []);
    rollbackSelectedIds.value = record.projectIds.filter((projectId) => !done.has(projectId));
  }
}

const previewVisible = ref(false);
const rollbackDialogVisible = ref(false);
const rollbackRecord = ref<ReleaseRecord | null>(null);
const rollbackSelectedIds = ref<string[]>([]);
const stagedReplaceDialogVisible = ref(false);
const stagedReplaceRecord = ref<ReleaseRecord | null>(null);
const stagedReplaceBackupMode = ref<BackupMode>("full");

async function refreshReleases() {
  releases.value = await api.getReleases();
}

const historyGroupFilter = ref("all");

const historyGroupOptions = computed(() => {
  const options: { id: string; name: string }[] = [];
  for (const group of config.value?.backendGroups ?? [])
    options.push({ id: group.id, name: group.name });
  for (const record of releases.value) {
    if (!options.some((item) => item.id === record.groupId)) options.push({ id: record.groupId, name: record.groupName });
  }
  return options;
});

const visibleReleases = computed(() => {
  if (historyGroupFilter.value === "all") return releases.value;
  return releases.value.filter((record) => record.groupId === historyGroupFilter.value);
});

async function deleteReleaseRecord(record: ReleaseRecord) {
  try {
    await ElMessageBox.confirm(
      `确认删除发布记录「${record.releaseName}」？删除后不可恢复，服务器上的备份目录不会自动清理。`,
      "删除确认",
      { type: "warning", confirmButtonText: "删除" }
    );
    await api.deleteRelease(record.id);
    await refreshReleases();
    ElMessage.success("已删除");
  } catch (error) {
    if (error === "cancel" || error === "close") return;
    ElMessage.error(String(error));
  }
}
const previewLoading = ref(false);
const previewTab = ref("");
const previewProjects = ref<ProjectPackPreview[]>([]);
const previewPaths = ref<Record<string, string[]>>({});
const previewCheckedCounts = reactive<Record<string, number>>({});
const previewExpandedKeys = reactive<Record<string, string[]>>({});
const previewDefaultCheckedKeys = reactive<Record<string, string[]>>({});
type PreviewTreeExpose = {
  getCheckedKeys: (leafOnly?: boolean) => string[];
  setCheckedKeys: (keys: string[]) => void;
};

const previewTreeRefs = new Map<string, PreviewTreeExpose>();

function bindPreviewTree(projectId: string, element: unknown) {
  if (element && typeof element === "object" && "getCheckedKeys" in element && "setCheckedKeys" in element)
    previewTreeRefs.set(projectId, element as PreviewTreeExpose);
  else previewTreeRefs.delete(projectId);
}

function collectIncludedPaths(nodes: PackTreeNode[]): string[] {
  const paths: string[] = [];
  for (const node of nodes) {
    if (!node.isDir && node.included) paths.push(node.path);
    if (node.children?.length) paths.push(...collectIncludedPaths(node.children));
  }
  return paths;
}

function collectSelectableFilePaths(nodes: PackTreeNode[]): string[] {
  const paths: string[] = [];
  for (const node of nodes) {
    if (!node.isDir && !node.ignored) paths.push(node.path);
    if (node.children?.length) paths.push(...collectSelectableFilePaths(node.children));
  }
  return paths;
}

function collectDefaultExpandedKeys(nodes: PackTreeNode[]): string[] {
  const paths: string[] = [];
  for (const node of nodes) {
    if (node.ignored) continue;
    if (node.isDir) paths.push(node.path);
  }
  return paths;
}

function refreshPreviewChecked(projectId: string) {
  nextTick(() => {
    const tree = previewTreeRefs.get(projectId);
    if (!tree) return;
    previewCheckedCounts[projectId] = tree
      .getCheckedKeys(true)
      .filter((path) => !path.endsWith("/")).length;
  });
}

function setPreviewChecked(projectId: string, checked: boolean) {
  const tree = previewTreeRefs.get(projectId);
  const project = previewProjects.value.find((item) => item.projectId === projectId);
  if (!tree || !project) return;
  tree.setCheckedKeys(checked ? collectSelectableFilePaths(project.tree) : []);
  refreshPreviewChecked(projectId);
}

function previewTabLabel(item: ProjectPackPreview) {
  const checked = previewCheckedCounts[item.projectId] ?? item.includedCount;
  const parts = [`已选 ${checked} 个`];
  if (item.oldCount) parts.push(`${item.oldCount} 个未达日期`);
  if (item.ignoredCount) parts.push(`${item.ignoredCount} 个已忽略`);
  return `${item.projectName}（${parts.join("，")}）`;
}

const previewSummary = computed(() => {
  const ids = selectedProjectIds.value.filter((id) => previewPaths.value[id]?.length);
  if (ids.length === 0) return "";
  const total = ids.reduce((sum, id) => sum + (previewPaths.value[id]?.length || 0), 0);
  return `已按预览确认 ${ids.length} 个项目，共 ${total} 个文件`;
});

watch(selectedProjectIds, () => {
  previewPaths.value = {};
});

async function openPreview() {
  if (!selectedGroup.value || selectedProjectIds.value.length === 0) {
    ElMessage.warning("请先勾选要部署的项目");
    return;
  }
  previewLoading.value = true;
  previewVisible.value = true;
  previewTreeRefs.clear();
  try {
    previewProjects.value = await api.previewBackendPack(
      selectedGroupId.value,
      selectedProjectIds.value,
      deployNewerThan.value || ""
    );
    previewTab.value = previewProjects.value[0]?.projectId || "";
    for (const key of Object.keys(previewExpandedKeys)) delete previewExpandedKeys[key];
    for (const key of Object.keys(previewDefaultCheckedKeys)) delete previewDefaultCheckedKeys[key];
    for (const item of previewProjects.value) {
      previewCheckedCounts[item.projectId] = item.includedCount;
      previewExpandedKeys[item.projectId] = collectDefaultExpandedKeys(item.tree);
      previewDefaultCheckedKeys[item.projectId] = collectIncludedPaths(item.tree);
    }
    await nextTick();
    for (const item of previewProjects.value) refreshPreviewChecked(item.projectId);
  } catch (error) {
    previewVisible.value = false;
    ElMessage.error(String(error));
  } finally {
    previewLoading.value = false;
  }
}

function confirmPreview() {
  const next: Record<string, string[]> = {};
  for (const item of previewProjects.value) {
    const tree = previewTreeRefs.get(item.projectId);
    const keys = tree?.getCheckedKeys(true) ?? collectIncludedPaths(item.tree);
    next[item.projectId] = keys.filter((path) => !path.endsWith("/"));
  }
  previewPaths.value = next;
  previewVisible.value = false;
  ElMessage.success("已按预览勾选，开始部署时只上传这些文件");
}

watch(
  () => task.finalState.value,
  (state) => {
    if (state === "success") refreshReleases();
  }
);

function remoteTargetPath(project: BackendProject) {
  return (project.remoteAppDir || "").replace(/[\\/]+$/, "");
}

function blankProjectExtra() {
  return {
    ignoreRules: "",
    whitelistRules: "",
    newerThan: null as string | null,
  };
}

function releaseStatusMeta(status: string): { label: string; type: "success" | "warning" | "info" | "danger" } {
  if (status === "success") return { label: "成功", type: "success" };
  if (status === "staged") return { label: "待替换", type: "warning" };
  if (status === "rolled_back") return { label: "已回滚", type: "info" };
  if (status === "rollback") return { label: "回滚完成", type: "info" };
  return { label: "失败", type: "danger" };
}

function releaseRowStatusMeta(record: ReleaseRecord): { label: string; type: "success" | "warning" | "info" | "danger" } {
  const rolledCount = (record.rolledBackProjectIds ?? []).length;
  if (record.status === "success" && rolledCount > 0)
    return { label: "部分回滚", type: "warning" };
  return releaseStatusMeta(record.status);
}

// ===== 配置管理 =====
const projectDialogVisible = ref(false);
const isNewProject = ref(false);
const projectForm = reactive<BackendProject>({
  id: "",
  name: "",
  localBinDir: "",
  remoteAppDir: "",
  healthCheckUrl: "",
  healthCheckRetries: 10,
  healthCheckDelaySecs: 3,
  stopScript: IIS_STOP_SCRIPT,
  startScript: IIS_START_SCRIPT,
  stopIisBeforeReplace: false,
  ignoreRules: "",
  whitelistRules: "",
  newerThan: null,
});

async function persistConfig() {
  if (!config.value) return;
  if (isLinuxGroup.value && [selectedGroup.value?.stagingDir, selectedGroup.value?.backupDir].some((path) => !path?.startsWith("/"))) {
    ElMessage.warning("请填写 Linux 绝对中转目录和备份目录");
    return;
  }
  await api.saveConfig(config.value);
  ElMessage.success("配置已保存");
}

async function addGroup() {
  if (!config.value) return;
  try {
    const { value } = await ElMessageBox.prompt("请输入负载组名称", "添加负载组", {
      confirmButtonText: "添加",
      inputPlaceholder: "如 service组",
      inputValidator: (name: string) => {
        const trimmed = name?.trim() ?? "";
        if (!trimmed) return "请输入负载组名称";
        if (config.value?.backendGroups.some((group) => group.name === trimmed)) return "该负载组已存在";
        return true;
      },
    });
    const name = String(value).trim();
    const newGroup: BackendGroup = {
      id: `group-${Date.now()}`,
      name,
      serverIds: [],
      primaryServerId: null,
      secondaryServerId: null,
      stagingDir: "",
      backupDir: "",
      copyMode: "upload",
      projects: [],
    };
    config.value.backendGroups.push(newGroup);
    await api.saveConfig(config.value);
    selectGroup(newGroup.id);
    activeTab.value = "settings";
    ElMessage.success("已添加负载组，请完善配置");
  } catch {
    return;
  }
}

function backendGroupIndex(groupId: string): number {
  if (!config.value) return -1;
  return config.value.backendGroups.findIndex((group) => group.id === groupId);
}

async function moveBackendGroup(groupId: string, delta: number) {
  if (!config.value) return;
  const list = config.value.backendGroups;
  const index = backendGroupIndex(groupId);
  const nextIndex = index + delta;
  if (index < 0 || nextIndex < 0 || nextIndex >= list.length) return;
  const [item] = list.splice(index, 1);
  list.splice(nextIndex, 0, item);
  await api.saveConfig(config.value);
}

async function removeGroup(groupId: string) {
  if (!config.value) return;
  const group = config.value.backendGroups.find((item) => item.id === groupId);
  if (!group) return;
  try {
    await ElMessageBox.confirm(
      `确认删除负载组 ${group.name} 及其全部项目配置？`,
      "删除确认",
      { type: "warning", confirmButtonText: "删除" }
    );
    config.value.backendGroups = config.value.backendGroups.filter((item) => item.id !== groupId);
    await api.saveConfig(config.value);
    if (selectedGroupId.value === groupId) {
      if (config.value.backendGroups.length > 0) selectGroup(config.value.backendGroups[0].id);
      else selectedGroupId.value = "";
    }
    ElMessage.success("已删除");
  } catch (error) {
    if (error === "cancel" || error === "close") return;
    ElMessage.error(String(error));
  }
}

function openAddProject() {
  isNewProject.value = true;
  ignoreRuleDraft.value = "";
  whitelistRuleDraft.value = "";
  Object.assign(projectForm, {
    id: `project-${Date.now()}`,
    name: "",
    localBinDir: "",
    remoteAppDir: "",
    healthCheckUrl: "",
    healthCheckRetries: 10,
    healthCheckDelaySecs: 3,
    stopScript: isLinuxGroup.value ? "" : IIS_STOP_SCRIPT,
    startScript: isLinuxGroup.value ? "" : IIS_START_SCRIPT,
    stopIisBeforeReplace: false,
    ...blankProjectExtra(),
  });
  projectDialogVisible.value = true;
}

function openEditProject(project: BackendProject) {
  isNewProject.value = false;
  ignoreRuleDraft.value = "";
  whitelistRuleDraft.value = "";
  Object.assign(projectForm, JSON.parse(JSON.stringify(project)));
  if (!isLinuxGroup.value && !projectForm.stopScript && !projectForm.startScript && projectForm.stopIisBeforeReplace !== false) {
    projectForm.stopScript = IIS_STOP_SCRIPT;
    projectForm.startScript = IIS_START_SCRIPT;
  }
  if (!projectForm.stopScript) projectForm.stopScript = "";
  if (!projectForm.startScript) projectForm.startScript = "";
  projectForm.ignoreRules = projectForm.ignoreRules || "";
  projectForm.whitelistRules = projectForm.whitelistRules || "";
  projectForm.newerThan = projectForm.newerThan || null;
  projectDialogVisible.value = true;
}

async function applyServicePreset(kind: "iis" | "java") {
  const stopScript = kind === "iis" ? IIS_STOP_SCRIPT : JAVA_STOP_SCRIPT;
  const startScript = kind === "iis" ? IIS_START_SCRIPT : JAVA_START_SCRIPT;
  const hasCustom =
    (projectForm.stopScript || "") !== "" || (projectForm.startScript || "") !== "";
  const sameAsTarget =
    projectForm.stopScript === stopScript && projectForm.startScript === startScript;
  if (hasCustom && !sameAsTarget) {
    await ElMessageBox.confirm("将覆盖当前停止/启动脚本，确认填入？", "填入方案", {
      type: "warning",
      confirmButtonText: "覆盖",
    });
  }
  projectForm.stopScript = stopScript;
  projectForm.startScript = startScript;
  projectForm.stopIisBeforeReplace = false;
}

async function clearServiceScripts() {
  if (projectForm.stopScript || projectForm.startScript) {
    await ElMessageBox.confirm("清空后替换时不会停止任何服务，确认？", "清空脚本", {
      type: "warning",
    });
  }
  projectForm.stopScript = "";
  projectForm.startScript = "";
  projectForm.stopIisBeforeReplace = false;
}

async function chooseLocalBinDir() {
  const selected = await openDialog({ directory: true });
  if (typeof selected === "string") projectForm.localBinDir = selected;
}

function splitRuleLines(text?: string | null) {
  return (text || "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

function addRuleLines(field: "ignoreRules" | "whitelistRules", rules: string[]) {
  const current = splitRuleLines(projectForm[field]);
  let added = 0;
  for (const raw of rules) {
    const trimmed = raw.trim();
    if (!trimmed || current.includes(trimmed)) continue;
    current.push(trimmed);
    added += 1;
  }
  if (added === 0) {
    ElMessage.info("规则已存在或为空");
    return;
  }
  projectForm[field] = current.join("\n");
}

function removeRuleLine(field: "ignoreRules" | "whitelistRules", rule: string) {
  projectForm[field] = splitRuleLines(projectForm[field])
    .filter((item) => item !== rule)
    .join("\n");
}

function splitDraftRules(text: string) {
  return text
    .split(/[,，]/)
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
}

function commitDraftRule(field: "ignoreRules" | "whitelistRules") {
  const draft = field === "ignoreRules" ? ignoreRuleDraft : whitelistRuleDraft;
  const rules = splitDraftRules(draft.value);
  if (!rules.length) return;
  addRuleLines(field, rules);
  draft.value = "";
}

async function copyRuleLines(field: "ignoreRules" | "whitelistRules") {
  const rules = splitRuleLines(projectForm[field]);
  if (rules.length === 0) {
    ElMessage.warning("暂无规则可复制");
    return;
  }
  await navigator.clipboard.writeText(rules.join(","));
  ElMessage.success("已复制，可用逗号分隔粘贴到输入框后回车");
}

function normalizeFsPath(path: string) {
  return path.replace(/[/\\]+$/, "").replace(/\\/g, "/");
}

// 把本机绝对路径转成相对产物目录的 gitignore 规则
function toProjectRelativeRule(absolutePath: string, isDirectory: boolean) {
  const root = normalizeFsPath(projectForm.localBinDir);
  const target = normalizeFsPath(absolutePath);
  if (!root) {
    ElMessage.warning("请先选择本地产物目录");
    return null;
  }
  const rootLower = root.toLowerCase();
  const targetLower = target.toLowerCase();
  if (targetLower === rootLower) {
    ElMessage.warning("请选择产物目录内的文件或文件夹，不能选根目录本身");
    return null;
  }
  if (!targetLower.startsWith(`${rootLower}/`)) {
    ElMessage.warning("请选择产物目录内的文件或文件夹");
    return null;
  }
  let relative = target.slice(root.length).replace(/^\/+/, "");
  if (isDirectory && !relative.endsWith("/")) relative += "/";
  return relative;
}

async function pickRulePaths(field: "ignoreRules" | "whitelistRules", directory: boolean) {
  if (!projectForm.localBinDir) {
    ElMessage.warning("请先选择本地产物目录");
    return;
  }
  const selected = await openDialog({
    directory,
    multiple: true,
    defaultPath: projectForm.localBinDir,
    title: directory ? "选择文件夹" : "选择文件",
  });
  if (!selected) return;
  const paths = Array.isArray(selected) ? selected : [selected];
  const rules: string[] = [];
  for (const absolutePath of paths) {
    const rule = toProjectRelativeRule(absolutePath, directory);
    if (rule) rules.push(rule);
  }
  if (rules.length) addRuleLines(field, rules);
}

async function saveProject() {
  if (!config.value || !selectedGroup.value) return;
  if (!projectForm.name || !projectForm.localBinDir || !projectForm.remoteAppDir) {
    ElMessage.warning("名称、本地产物目录、服务器应用目录为必填");
    return;
  }
  if (isLinuxGroup.value && !projectForm.remoteAppDir.startsWith("/")) {
    ElMessage.warning("请填写 Linux 绝对应用目录，如 /opt/myapp");
    return;
  }
  const clone: BackendProject = JSON.parse(JSON.stringify(projectForm));
  if (!clone.healthCheckUrl) clone.healthCheckUrl = null;
  clone.stopScript = clone.stopScript || "";
  clone.startScript = clone.startScript || "";
  clone.stopIisBeforeReplace = false;
  clone.ignoreRules = clone.ignoreRules || "";
  clone.whitelistRules = clone.whitelistRules || "";
  clone.newerThan = clone.newerThan || null;
  const group = selectedGroup.value;
  if (isNewProject.value) {
    group.projects.push(clone);
  } else {
    const index = group.projects.findIndex((item) => item.id === clone.id);
    if (index >= 0) group.projects.splice(index, 1, clone);
  }
  await api.saveConfig(config.value);
  projectDialogVisible.value = false;
  // 部署页勾选列表刷新
  selectedProjectIds.value = group.projects.map((project) => project.id);
  ElMessage.success("已保存");
}

async function removeProject(project: BackendProject) {
  if (!config.value || !selectedGroup.value) return;
  await ElMessageBox.confirm(`确认删除项目 ${project.name}？`, "删除确认", {
    type: "warning",
  });
  const group = selectedGroup.value;
  group.projects = group.projects.filter((item) => item.id !== project.id);
  await api.saveConfig(config.value);
  selectedProjectIds.value = group.projects.map((item) => item.id);
  ElMessage.success("已删除");
}
</script>

<template>
  <div v-if="config">
    <div class="view-header">
      <h2>后端部署</h2>
      <div class="header-actions">
        <el-select
          v-if="config.backendGroups.length > 0"
          :model-value="selectedGroupId"
          style="width: 300px"
          @change="selectGroup"
        >
          <el-option
            v-for="(group, index) in config.backendGroups"
            :key="group.id"
            :label="group.name"
            :value="group.id"
          >
            <div class="group-option">
              <span class="group-option-name">{{ group.name }}</span>
              <span class="group-option-actions" @mousedown.stop @click.stop>
                <button
                  type="button"
                  class="opt-btn"
                  :disabled="index <= 0"
                  @click="moveBackendGroup(group.id, -1)"
                >
                  上移
                </button>
                <button
                  type="button"
                  class="opt-btn"
                  :disabled="index >= config.backendGroups.length - 1"
                  @click="moveBackendGroup(group.id, 1)"
                >
                  下移
                </button>
                <button type="button" class="opt-btn is-danger" @click="removeGroup(group.id)">删除</button>
              </span>
            </div>
          </el-option>
        </el-select>
        <el-button @click="addGroup">添加负载组</el-button>
      </div>
    </div>
    <el-alert
      v-if="config.backendGroups.length === 0"
      title="尚未配置后端负载组，请点右上角「添加负载组」"
      type="warning"
      :closable="false"
      style="margin-bottom: 12px"
    />
    <el-tabs v-model="activeTab">
      <el-tab-pane label="部署" name="deploy">
        <el-form label-width="110px" style="max-width: 900px">
          <el-form-item label="部署方式">
            <el-radio-group v-model="deployMode">
              <el-radio-button value="full">上传并立即替换</el-radio-button>
              <el-radio-button value="stage">仅上传到中转</el-radio-button>
              <el-radio-button value="replace">从中转替换</el-radio-button>
            </el-radio-group>
            <div class="mode-description">{{ modeDescriptions[deployMode] }}</div>
          </el-form-item>

          <el-form-item v-if="selectedGroup" label="目标服务器">
            <span class="server-order">{{ groupServerNames(selectedGroup) }}</span>
          </el-form-item>

          <el-form-item v-if="selectedGroup" label="部署项目">
            <el-checkbox-group v-model="selectedProjectIds">
              <div
                v-for="project in selectedGroup.projects"
                :key="project.id"
                class="project-row"
              >
                <el-checkbox :value="project.id">
                  <b>{{ project.name }}</b>
                  <span class="project-path">
                    {{ project.localBinDir }} → {{ remoteTargetPath(project) }}
                  </span>
                </el-checkbox>
              </div>
            </el-checkbox-group>
            <div v-if="selectedGroup.projects.length === 0" class="project-path">
              该组还没有项目，请到「项目配置」页签添加
            </div>
          </el-form-item>

          <el-form-item
            v-if="deployMode !== 'replace'"
            label="发布名称"
          >
            <el-input
              v-model="featureName"
              placeholder="本次上线的功能名称，如：优惠券功能"
              style="width: 320px"
            >
              <template #prepend>{{ datePrefix }}-</template>
            </el-input>
          </el-form-item>
          <el-form-item v-else label="中转发布">
            <el-select
              v-model="stagedReleaseName"
              filterable
              allow-create
              default-first-option
              placeholder="选择待替换的发布，或输入中转目录名"
              style="width: 420px"
              @change="onStagedReleasePicked"
            >
              <el-option
                v-for="record in stagedReleases"
                :key="record.id"
                :label="`${record.releaseName}（${record.createdAt}）`"
                :value="record.releaseName"
              />
            </el-select>
          </el-form-item>

          <el-form-item v-if="deployMode !== 'replace'" label="备机同步方式">
            <span v-if="isLinuxGroup">通过 SSH 上传 zip 到各服务器</span>
            <el-radio-group v-else v-model="copyMode">
              <el-radio value="upload">SSH 分发 zip（推荐，不需要 D$）</el-radio>
              <el-radio value="smb">内网 SMB 复制</el-radio>
            </el-radio-group>
          </el-form-item>

          <el-form-item v-if="deployMode !== 'replace'" label="改动起始日">
            <el-date-picker
              v-model="deployNewerThan"
              type="date"
              value-format="YYYY-MM-DD"
              placeholder="清空则不过滤日期"
              clearable
            />
            <el-button style="margin-left: 8px" @click="deployNewerThan = todayIso()">今天</el-button>
            <div class="form-hint" style="margin-left: 0">
              只上传这一天及之后改过的文件，更早的留在线上不动。新加但日期较老的依赖请写到白名单，或在预览里勾选。每次进入部署页默认今天。
            </div>
          </el-form-item>

          <el-form-item v-if="deployMode !== 'stage'" label="备份范围">
            <el-radio-group v-model="backupMode">
              <el-radio value="full">完整备份</el-radio>
              <el-radio value="overwritten">仅备份要覆盖的文件</el-radio>
            </el-radio-group>
          </el-form-item>

          <el-form-item>
            <el-button
              v-if="deployMode !== 'replace'"
              size="large"
              :disabled="task.running.value"
              @click="openPreview"
            >
              预览文件
            </el-button>
            <el-button
              type="primary"
              size="large"
              :disabled="task.running.value"
              @click="startDeploy"
            >
              {{
                deployMode === "stage"
                  ? "上传到中转"
                  : deployMode === "replace"
                    ? "执行替换"
                    : "开始部署"
              }}
            </el-button>
            <span v-if="previewSummary" class="form-hint">{{ previewSummary }}</span>
          </el-form-item>
        </el-form>
        <TaskLogPanel
          :logs="task.logs.value"
          :running="task.running.value"
          :percent="task.percent.value"
          :step="task.step.value"
          :final-state="task.finalState.value"
          @cancel="task.cancel"
        />
      </el-tab-pane>

      <el-tab-pane label="发布历史 / 回滚" name="history">
        <div style="margin-bottom: 10px; display: flex; gap: 8px; align-items: center">
          <el-select v-model="historyGroupFilter" placeholder="全部负载组" style="width: 240px">
            <el-option label="全部负载组" value="all" />
            <el-option
              v-for="group in historyGroupOptions"
              :key="group.id"
              :label="group.name"
              :value="group.id"
            />
          </el-select>
          <el-button size="small" @click="refreshReleases">刷新</el-button>
        </div>
        <el-table :data="visibleReleases" stripe>
          <el-table-column prop="releaseName" label="发布名称" min-width="200" />
          <el-table-column prop="groupName" label="负载组" width="170" />
          <el-table-column label="项目" min-width="180">
            <template #default="{ row }">{{ releaseProjectLabels(row) }}</template>
          </el-table-column>
          <el-table-column prop="createdAt" label="时间" width="165" />
          <el-table-column label="状态" width="120">
            <template #default="{ row }">
              <el-tag :type="releaseRowStatusMeta(row).type">
                {{ releaseRowStatusMeta(row).label }}
              </el-tag>
            </template>
          </el-table-column>
          <el-table-column label="操作" width="200" fixed="right">
            <template #default="{ row }">
              <el-button
                v-if="row.status === 'staged'"
                size="small"
                type="primary"
                plain
                :disabled="task.running.value"
                @click="replaceStaged(row)"
              >
                执行替换
              </el-button>
              <el-button
                v-else-if="row.status === 'success'"
                size="small"
                type="warning"
                plain
                :disabled="task.running.value"
                @click="openRollbackDialog(row)"
              >
                回滚
              </el-button>
              <el-button
                size="small"
                type="danger"
                plain
                :disabled="task.running.value"
                @click="deleteReleaseRecord(row)"
              >
                删除
              </el-button>
            </template>
          </el-table-column>
        </el-table>
      </el-tab-pane>

      <el-tab-pane label="项目配置" name="settings">
        <template v-if="selectedGroup">
          <el-form label-width="110px" style="max-width: 760px">
            <el-form-item label="组名称">
              <el-input v-model="selectedGroup.name" style="width: 320px" />
            </el-form-item>
            <el-form-item label="组内服务器">
              <div style="width: 100%">
                <el-select
                  :model-value="selectedGroup.serverIds"
                  @update:model-value="updateGroupServers"
                  multiple
                  style="width: 100%"
                  placeholder="选择该组的所有服务器（高峰期可多加几台）"
                >
                  <el-option
                    v-for="server in config.servers"
                    :key="server.id"
                    :label="`${server.name} (${server.os === 'linux' ? 'Linux' : 'Windows'})`"
                    :value="server.id"
                    :disabled="groupServerDisabled(server)"
                  />
                </el-select>
                <div class="form-hint" style="margin: 6px 0 0">
                  每组使用同一种操作系统，部署时按选择顺序逐台替换。要切换系统，请先移除组内现有服务器。
                </div>
                <div
                  v-if="selectedGroup.serverIds && selectedGroup.serverIds.length > 1"
                  class="server-order"
                >
                  顺序：{{ selectedGroup.serverIds.map((id) => serverNameById(id)).join(" → ") }}
                </div>
              </div>
            </el-form-item>
            <el-form-item label="中转目录">
              <el-input
                v-model="selectedGroup.stagingDir"
                :placeholder="isLinuxGroup ? '如 /opt/deploy/staging' : '如 D:\\code\\sites\\devlop'"
                style="width: 420px"
              />
              <span class="form-hint">发布包上传解压位置（服务器上）</span>
            </el-form-item>
            <el-form-item label="备份目录">
              <el-input
                v-model="selectedGroup.backupDir"
                :placeholder="isLinuxGroup ? '如 /opt/deploy/backup' : '如 D:\\code\\sites\\backup'"
                style="width: 420px"
              />
              <span class="form-hint">替换前应用目录的备份位置（回滚数据源）</span>
            </el-form-item>
            <el-form-item label="备机同步">
              <span v-if="isLinuxGroup">通过 SSH 上传 zip 到各服务器</span>
              <el-radio-group v-else v-model="selectedGroup.copyMode">
                <el-radio value="upload">SSH 分发 zip</el-radio>
                <el-radio value="smb">内网 SMB 复制</el-radio>
              </el-radio-group>
              <span v-if="!isLinuxGroup" class="form-hint">默认 SSH 分发 zip：只传压缩包，走跳板机内网拷到各 Windows，无需配置 D$。SMB 才需要管理共享。</span>
            </el-form-item>
            <el-form-item>
              <el-button type="primary" @click="persistConfig">保存组配置</el-button>
            </el-form-item>
          </el-form>

          <div class="projects-header">
            <h3>项目列表</h3>
            <el-button size="small" type="primary" @click="openAddProject">
              添加项目
            </el-button>
          </div>
          <el-table :data="selectedGroup.projects" stripe>
            <el-table-column prop="name" label="项目" min-width="150" />
            <el-table-column
              prop="localBinDir"
              label="本地产物目录"
              min-width="260"
              show-overflow-tooltip
            />
            <el-table-column
              prop="remoteAppDir"
              label="服务器应用目录"
              min-width="240"
              show-overflow-tooltip
            />
            <el-table-column
              prop="healthCheckUrl"
              label="健康检查"
              min-width="200"
              show-overflow-tooltip
            />
            <el-table-column label="操作" width="180" fixed="right">
              <template #default="{ row }">
                <el-button @click="openEditProject(row)">编辑</el-button>
                <el-button type="danger" plain @click="removeProject(row)">删除</el-button>
              </template>
            </el-table-column>
          </el-table>
        </template>
        <div v-else class="form-hint" style="margin-left: 0">请先在右上角添加负载组</div>
      </el-tab-pane>
    </el-tabs>

    <el-dialog v-model="stagedReplaceDialogVisible" title="确认中转发布替换" width="560px">
      <p v-if="stagedReplaceRecord" class="form-hint" style="margin-left: 0; margin-bottom: 12px">
        将把「{{ stagedReplaceRecord.releaseName }}」的中转内容替换到 {{ stagedReplaceRecord.groupName }} 线上目录。
        <br />本次替换的项目包括 {{ releaseProjectLabels(stagedReplaceRecord) }}。
      </p>
      <el-form-item label="备份范围">
        <el-radio-group v-model="stagedReplaceBackupMode">
          <el-radio value="full">完整备份</el-radio>
          <el-radio value="overwritten">仅备份要覆盖的文件</el-radio>
        </el-radio-group>
      </el-form-item>
      <template #footer>
        <el-button @click="stagedReplaceDialogVisible = false">取消</el-button>
        <el-button type="primary" :disabled="task.running.value" @click="confirmReplaceStaged">
          执行替换
        </el-button>
      </template>
    </el-dialog>

    <el-dialog v-model="rollbackDialogVisible" title="选择要回滚的项目" width="560px">
      <p v-if="rollbackRecord" class="form-hint" style="margin-left: 0; margin-bottom: 12px">
        将把「{{ rollbackRecord.groupName }}」中勾选的项目恢复到「{{ rollbackRecord.releaseName }}」发布前的备份，可只选其中若干个。
        <template v-if="rollbackRecord.backupMode === 'overwritten'">
          回滚只恢复已备份文件，本次发布新增的文件会保留。
        </template>
      </p>
      <div style="margin-bottom: 10px">
        <el-button size="small" @click="selectRollbackProjects('all')">全选</el-button>
        <el-button
          v-if="rollbackRecord && (rollbackRecord.rolledBackProjectIds ?? []).length"
          size="small"
          @click="selectRollbackProjects('remaining')"
        >
          只选未回滚
        </el-button>
      </div>
      <el-checkbox-group v-if="rollbackRecord" v-model="rollbackSelectedIds">
        <div
          v-for="projectId in rollbackRecord.projectIds"
          :key="projectId"
          class="project-row"
        >
          <el-checkbox :value="projectId">
            <b>{{ rollbackProjectLabel(projectId) }}</b>
            <el-tag
              v-if="isProjectRolledBack(rollbackRecord, projectId)"
              size="small"
              type="info"
              style="margin-left: 8px"
            >
              已回滚
            </el-tag>
          </el-checkbox>
        </div>
      </el-checkbox-group>
      <template #footer>
        <el-button @click="rollbackDialogVisible = false">取消</el-button>
        <el-button
          type="warning"
          :disabled="rollbackSelectedIds.length === 0 || task.running.value"
          @click="confirmRollback"
        >
          确认回滚
        </el-button>
      </template>
    </el-dialog>

    <el-dialog
      v-model="projectDialogVisible"
      :title="isNewProject ? '添加项目' : '编辑项目'"
      width="900px"
    >
      <el-form label-width="120px">
        <el-form-item label="项目名称">
          <el-input v-model="projectForm.name" placeholder="如 service/rest" />
        </el-form-item>
        <el-form-item label="本地产物目录">
          <el-input
            v-model="projectForm.localBinDir"
            placeholder="如 D:\Code\JianYue\build-info\to-backend\admin"
          >
            <template #append>
              <el-button @click="chooseLocalBinDir">选择</el-button>
            </template>
          </el-input>
        </el-form-item>
        <el-form-item label="服务器应用目录">
          <el-input
            v-model="projectForm.remoteAppDir"
            :placeholder="isLinuxGroup ? '如 /opt/myapp' : '如 D:\\code\\sites\\to\\brand-service\\admin'"
          />
        </el-form-item>
        <el-form-item label="忽略规则">
          <div class="rule-tag-editor">
            <div v-if="splitRuleLines(projectForm.ignoreRules).length" class="rule-tag-list">
              <el-tag
                v-for="rule in splitRuleLines(projectForm.ignoreRules)"
                :key="`ignore-${rule}`"
                closable
                effect="plain"
                @close="removeRuleLine('ignoreRules', rule)"
              >
                {{ rule }}
              </el-tag>
            </div>
            <div v-else class="rule-tag-empty">暂无规则，可选择产物目录内的文件/文件夹，或手动输入</div>
            <div class="rule-tag-actions">
              <el-button @click="pickRulePaths('ignoreRules', false)">选择文件</el-button>
              <el-button @click="pickRulePaths('ignoreRules', true)">选择文件夹</el-button>
              <el-button @click="copyRuleLines('ignoreRules')">复制</el-button>
              <el-input
                v-model="ignoreRuleDraft"
                placeholder="多个规则用逗号分隔后回车，如 Configs/,*.pdb"
                @keyup.enter="commitDraftRule('ignoreRules')"
              />
            </div>
          </div>
          <div class="form-hint" style="margin-left: 0">匹配到的文件和目录不会打包、也不会覆盖线上（环境配置、模板等请加在这里）。</div>
        </el-form-item>
        <el-form-item label="白名单">
          <div class="rule-tag-editor">
            <div v-if="splitRuleLines(projectForm.whitelistRules).length" class="rule-tag-list">
              <el-tag
                v-for="rule in splitRuleLines(projectForm.whitelistRules)"
                :key="`whitelist-${rule}`"
                type="success"
                closable
                effect="plain"
                @close="removeRuleLine('whitelistRules', rule)"
              >
                {{ rule }}
              </el-tag>
            </div>
            <div v-else class="rule-tag-empty">暂无规则，可选择产物目录内的文件/文件夹，或手动输入</div>
            <div class="rule-tag-actions">
              <el-button @click="pickRulePaths('whitelistRules', false)">选择文件</el-button>
              <el-button @click="pickRulePaths('whitelistRules', true)">选择文件夹</el-button>
              <el-button @click="copyRuleLines('whitelistRules')">复制</el-button>
              <el-input
                v-model="whitelistRuleDraft"
                placeholder="多个规则用逗号分隔后回车，如 a.dll,b.dll"
                @keyup.enter="commitDraftRule('whitelistRules')"
              />
            </div>
          </div>
          <div class="form-hint" style="margin-left: 0">新加的依赖如果文件日期比较老，加到这里就会上传。忽略规则优先于白名单。</div>
        </el-form-item>
        <el-form-item label="健康检查地址">
          <el-input
            v-model="projectForm.healthCheckUrl"
            placeholder="服务器本机可访问的地址，如 http://localhost:8083/swagger，留空跳过"
          />
        </el-form-item>
        <el-form-item label="重试次数/间隔">
          <el-input-number
            v-model="projectForm.healthCheckRetries"
            :min="1"
            :max="60"
          />
          <span style="margin: 0 8px">次，每次间隔</span>
          <el-input-number
            v-model="projectForm.healthCheckDelaySecs"
            :min="1"
            :max="60"
          />
          <span style="margin-left: 8px">秒</span>
        </el-form-item>
        <el-form-item label="停止/启动脚本">
          <div class="script-toolbar">
            <template v-if="!isLinuxGroup">
              <el-button size="small" @click="applyServicePreset('iis')">填入 IIS 方案</el-button>
              <el-button size="small" @click="applyServicePreset('java')">填入 Java 方案</el-button>
            </template>
            <el-button size="small" @click="clearServiceScripts">清空</el-button>
          </div>
          <div class="form-hint" style="margin: 0 0 8px">
            <template v-if="isLinuxGroup">使用 sh，可填写服务启停命令。以下占位符会转义为完整参数，无需另加引号：</template>
            <template v-else>只停本项目关联的站点/程序池或 Windows 服务，不会停整个 IIS。Java 方案请把脚本里的服务名改成实际名称。占位符</template>
            <code>{{ "{appDir}" }}</code>
            <code>{{ "{appBin}" }}</code>
            <code>{{ "{projectName}" }}</code>
            <template v-if="!isLinuxGroup">部署时自动替换。不要写 exit，以免跳过启动脚本。</template>
          </div>
          <el-input
            v-model="projectForm.stopScript"
            type="textarea"
            :autosize="{ minRows: 8, maxRows: 16 }"
            :placeholder="isLinuxGroup ? '替换前停止脚本（sh，可选）' : '替换前停止脚本（PowerShell）'"
            class="script-textarea"
          />
          <el-input
            v-model="projectForm.startScript"
            type="textarea"
            :autosize="{ minRows: 6, maxRows: 12 }"
            :placeholder="isLinuxGroup ? '替换后启动脚本（sh，可选）' : '替换后启动脚本（PowerShell）'"
            class="script-textarea"
            style="margin-top: 8px"
          />
        </el-form-item>
      </el-form>
      <template #footer>
        <el-button @click="projectDialogVisible = false">取消</el-button>
        <el-button type="primary" @click="saveProject">保存</el-button>
      </template>
    </el-dialog>

    <el-dialog v-model="previewVisible" title="部署文件预览" width="860px" top="8vh">
      <div v-loading="previewLoading">
        <p class="form-hint" style="margin: 0 0 10px 0">
          默认勾选将要上传的文件，上方个数随勾选变化。按修改时间从新到旧排列；灰色「早于改动起始日」可勾选补上；浅色「忽略规则」默认折叠且不勾选，勾上后本次会上传。
        </p>
        <el-tabs v-if="previewProjects.length > 0" v-model="previewTab">
          <el-tab-pane
            v-for="item in previewProjects"
            :key="item.projectId"
            :name="item.projectId"
          >
            <template #label>{{ previewTabLabel(item) }}</template>
            <div class="preview-tree-toolbar">
              <el-button size="small" @click="setPreviewChecked(item.projectId, true)">全选</el-button>
              <el-button size="small" @click="setPreviewChecked(item.projectId, false)">全不选</el-button>
              <span class="form-hint" style="margin-left: 0">当前已选 {{ previewCheckedCounts[item.projectId] ?? item.includedCount }} 个文件</span>
            </div>
            <div class="pack-tree-wrap">
              <el-tree
                :ref="(element: unknown) => bindPreviewTree(item.projectId, element)"
                :data="item.tree"
                show-checkbox
                node-key="path"
                :default-checked-keys="previewDefaultCheckedKeys[item.projectId] || []"
                :default-expanded-keys="previewExpandedKeys[item.projectId] || []"
                :expand-on-click-node="false"
                :auto-expand-parent="false"
                :props="{ label: 'name', children: 'children' }"
                @check="() => refreshPreviewChecked(item.projectId)"
              >
                <template #default="{ data }">
                  <span class="pack-tree-node" :class="{ 'is-ignored': data.ignored }">
                    <span>{{ data.name }}</span>
                    <span v-if="!data.isDir" class="pack-tree-meta">
                      {{ data.modifiedAt }}
                      <em v-if="data.reason">{{ data.reason }}</em>
                    </span>
                    <span v-else-if="data.ignored" class="pack-tree-meta">
                      <em>忽略规则</em>
                    </span>
                  </span>
                </template>
              </el-tree>
            </div>
          </el-tab-pane>
        </el-tabs>
      </div>
      <template #footer>
        <el-button @click="previewVisible = false">取消</el-button>
        <el-button type="primary" :disabled="previewLoading || previewProjects.length === 0" @click="confirmPreview">
          按勾选部署
        </el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped>
.view-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 12px;
  padding: 12px 14px;
  border: 1px solid var(--app-border, #2a3344);
  border-radius: var(--app-radius, 8px);
  background: var(--app-panel, #151a22);
}
.view-header h2 {
  margin: 0;
}
.header-actions {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}
.group-option {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  width: 100%;
}
.group-option-name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.group-option-actions {
  display: none;
  flex-shrink: 0;
  align-items: center;
  gap: 4px;
}
.group-option:hover .group-option-actions {
  display: flex;
}
.opt-btn {
  padding: 0;
  border: none;
  background: transparent;
  font-size: 12px;
  line-height: 1;
  color: var(--el-text-color-secondary);
  cursor: pointer;
}
.opt-btn:hover:not(:disabled) {
  color: var(--el-color-primary);
}
.opt-btn.is-danger:hover:not(:disabled) {
  color: var(--el-color-danger);
}
.opt-btn:disabled {
  cursor: default;
  opacity: 0.35;
}
.form-hint {
  margin-left: 12px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.mode-description {
  width: 100%;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  margin-top: 4px;
}
.server-order {
  font-size: 13px;
  color: var(--el-text-color-regular);
}
.project-row {
  line-height: 2.2;
  padding: 6px 10px;
  margin-bottom: 6px;
  border: 1px solid var(--app-border, #2a3344);
  border-radius: var(--app-radius, 8px);
  background: var(--app-bg, #0f1218);
}
.project-path {
  margin-left: 10px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.projects-header {
  display: flex;
  align-items: center;
  gap: 12px;
  margin: 16px 0 10px;
  padding: 10px 12px;
  border: 1px solid var(--app-border, #2a3344);
  border-radius: var(--app-radius, 8px);
  background: var(--app-panel, #151a22);
}
.projects-header h3 {
  margin: 0;
}
.script-toolbar {
  display: flex;
  gap: 8px;
  margin-bottom: 8px;
}
.rule-tag-editor {
  width: 100%;
}
.rule-tag-list {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-bottom: 8px;
}
.rule-tag-empty {
  margin-bottom: 8px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.rule-tag-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  align-items: center;
}
.rule-tag-actions .el-input {
  width: 320px;
}
.script-textarea :deep(textarea) {
  font-family: Consolas, "Courier New", monospace;
  font-size: 12px;
  line-height: 1.45;
}
.preview-tree-toolbar {
  display: flex;
  gap: 8px;
  margin-bottom: 8px;
}
.pack-tree-wrap {
  max-height: 56vh;
  overflow: auto;
  padding: 8px;
  border: 1px solid var(--app-border, #2a3344);
  border-radius: var(--app-radius, 8px);
  background: var(--app-bg, #0f1218);
}
.pack-tree-node {
  display: inline-flex;
  align-items: baseline;
  gap: 10px;
}
.pack-tree-node.is-ignored {
  color: var(--el-text-color-placeholder);
  opacity: 0.72;
}
.pack-tree-meta {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.pack-tree-meta em {
  font-style: normal;
  margin-left: 6px;
  color: var(--el-color-warning);
}
.pack-tree-node.is-ignored .pack-tree-meta,
.pack-tree-node.is-ignored .pack-tree-meta em {
  color: var(--el-text-color-placeholder);
}
</style>
