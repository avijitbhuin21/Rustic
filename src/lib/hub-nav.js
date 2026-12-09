import { useAgent } from '@/state/agent';
import { useExplorer } from '@/state/explorer';
import { useExternalAgents } from '@/state/external-agents';

/** Switch the agent panel to the hub project and open the chat that spawned a task. */
export function openHubParent(hubTaskId) {
  const hub = useExplorer.getState().hubProject;
  if (!hub || !hubTaskId) return;
  useExternalAgents.getState().closeSessionView();
  const agent = useAgent.getState();
  if (agent.activeProject.id !== hub.id) {
    agent.setActiveProject({ id: hub.id, name: hub.name, root: hub.root_path });
    useExplorer.getState().setActiveProject(hub.id);
  }
  useAgent.getState().setActiveTask(hubTaskId);
}
