"""Run on Linux (the workspace runtime platform): python3 -m unittest discover -s tests -p test_provider_delegate.py."""
import importlib.util
import json
import os
from pathlib import Path
import unittest
import tempfile
import subprocess
from unittest.mock import patch

path=Path(__file__).resolve().parents[1]/'crates/harness-server/src/provider_delegate.py'
spec=importlib.util.spec_from_file_location('delegate',path)
bridge=importlib.util.module_from_spec(spec)
spec.loader.exec_module(bridge)


class DelegateTests(unittest.TestCase):
    def test_all_routes_accept_only_bounded_context(self):
        for provider in bridge.PROVIDERS:
            bridge.validate(provider,'Review the supplied function.')
        for provider,prompt in [('shell','task'),('codex',''),('claude','é'*24001)]:
            with self.assertRaises(ValueError):bridge.validate(provider,prompt)

    def test_recursive_delegation_blocked(self):
        with patch.dict(os.environ,{'HARNESS_DELEGATION_CHILD':'1'}):
            for provider in bridge.PROVIDERS:
                with self.assertRaises(ValueError):bridge.validate(provider,'task')

    def test_claude_auth_errors_are_not_success(self):
        self.assertEqual(bridge.parse_result('claude',json.dumps({'subtype':'success','result':'answer'})),'answer')
        with self.assertRaises(RuntimeError):
            bridge.parse_result('claude',json.dumps({'is_error':True,'result':'Not signed in'}))

    def test_codex_failure_and_final_answer(self):
        events=[{'type':'thread.started','thread_id':'id'},{'type':'item.completed','item':{'type':'agent_message','text':'answer'}}]
        self.assertEqual(bridge.parse_result('codex','\n'.join(map(json.dumps,events))),'answer')
        with self.assertRaises(RuntimeError):bridge.parse_result('codex',json.dumps({'type':'turn.failed','error':'quota'}))

    def test_worker_permissions_and_no_shell_interpolation(self):
        claude=bridge.command('claude');codex=bridge.command('codex')
        self.assertIn('--safe-mode',claude)
        self.assertEqual(claude[claude.index('--tools')+1],'')
        self.assertIn('--ignore-user-config',codex)
        self.assertEqual(codex[codex.index('--sandbox')+1],'read-only')
        self.assertIn('shell_tool',codex)
        self.assertEqual(codex[-1],'-')

    def test_mcp_discovery_and_unknown_tool(self):
        result=bridge.rpc({'method':'tools/list'})
        self.assertEqual(result['tools'][0]['inputSchema']['properties']['provider']['enum'],list(bridge.PROVIDERS))
        with self.assertRaises(ValueError):bridge.rpc({'method':'tools/call','params':{'name':'shell'}})

    def test_mcp_returns_provider_errors(self):
        with patch.object(bridge,'ask',side_effect=RuntimeError('not signed in')):
            result=bridge.rpc({'method':'tools/call','params':{'name':'delegate_agent','arguments':{'provider':'claude','prompt':'task'}}})
            self.assertTrue(result['isError'])
            self.assertIn('not signed in',result['content'][0]['text'])

    def test_work_mode_can_edit_and_test_and_reports_real_results(self):
        replies=iter([json.dumps({'action':'shell','command':"printf 'print(2+2)\\n' > proof.py && python3 proof.py"}),
                      json.dumps({'action':'done','summary':'Created and executed proof.py.'})])
        with tempfile.TemporaryDirectory() as root, patch.object(bridge,'local_answer',side_effect=lambda *_:next(replies)):
            result=json.loads(bridge.deepseek_work('Create a proof file and test it.',root))
            self.assertEqual(result['status'],'completed')
            self.assertTrue((Path(root)/'proof.py').is_file())
            self.assertEqual(result['steps'][0]['exit_code'],0)
            self.assertEqual(result['steps'][0]['stdout'].strip(),'4')

    def test_worker_budget_and_failures_are_not_claimed_as_success(self):
        with tempfile.TemporaryDirectory() as root, patch.object(bridge,'local_answer',return_value=json.dumps({'action':'shell','command':'exit 9'})):
            result=json.loads(bridge.deepseek_work('Task',root))
            self.assertEqual(result['status'],'incomplete')
            self.assertEqual(len(result['steps']),8)
            self.assertTrue(all(step['exit_code']==9 for step in result['steps']))
        with tempfile.TemporaryDirectory() as root, patch.object(bridge,'local_answer',return_value='not JSON'):
            self.assertEqual(json.loads(bridge.deepseek_work('Task',root))['status'],'incomplete')

    def test_work_commands_are_explicit_and_workspace_is_required(self):
        self.assertIn('workspace-write',bridge.command('codex','work'))
        self.assertIn('Read,Glob,Grep,Edit,Write,Bash',bridge.command('claude','work'))
        with patch.object(Path,'cwd',return_value=Path('/tmp')):
            with self.assertRaises(ValueError):bridge.workspace()

    def test_command_deadline_cancels_process(self):
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaises(subprocess.TimeoutExpired):
                bridge.execute(['/bin/sh','-c','sleep 30'],'',root,1)


if __name__=='__main__':unittest.main()
