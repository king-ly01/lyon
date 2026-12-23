# M0 回归索引

下表的 B 编号来自双仓验收清单。另列 26 个 Rust 行为检查点，以测试名定位，不自行推断未提供的历史编号。PTY 用例在 `zero_regression_matrix.py` 中通过 tmux 驱动实际二进制，读取真实屏幕单元和回环模型的请求。

| 编号 | 真实 PTY 验证 |
|---|---|
| B03 | Responses 主动压缩及同一轮多工具后自动压缩，摘要进入后续请求且 input 无 system 项 |
| B06 | 新会话首个请求不继承 notes 和上一轮文本 |
| B20 | 首次 100 行 SSE 流，逐页回滚找齐行号、End 返回 |
| B22 | 240 ms 内 8 次窗口变化，尾部行号连续，无重复提示和状态 |
| B23 | 38 列切到 120 列，长文本恢复成完整单行 |
| B25 | 逐字符 Markdown，反引号内部管道、中文、Emoji、数字、引用、Tab |
| B27 | 模型列表单项唯一，光标和名称的屏幕列宽 |
| B28 | SQLite 拒绝更新会话标题，错误只显示一次 |
| B30 | 日语界面有假名且无常见中文启动词 |
| B36 | 部分成功为黄色感叹号，默认折叠，详情开关能展开和收起 |

## 配套 Rust 回归（测试名可由测试运行器定位）

| 行为 | 测试名 |
|---|---|
| 压缩不改写原会话 | `auto_compaction_is_atomic_private_and_preserves_transcript` |
| 取消压缩后保留用户输入 | `cancelling_after_auto_compaction_before_the_first_reply_keeps_the_prompt` |
| 长摘要超出事件缓冲仍可完成 | `compaction_drains_a_streamed_summary_longer_than_the_event_buffer` |
| 临时上下文不进入历史 | `request_context_never_enters_history_even_after_compaction` |
| 会话授权隔离 | `session_policy_and_grants_do_not_leak_to_new_session` |
| 忙时切换会话不串流 | `resume_while_busy_cancels_old_turn_clears_queue_and_does_not_leak_events` |
| 定时任务会话绑定 | `bound_schedule_cancels_tasks_when_session_or_workspace_changes` |
| 并发工具按调用 ID 配对 | `parallel_tool_calls_pair_by_call_id_and_keep_status_until_all_finish` |
| 流式代码围栏 | `clean_stream_and_raw_fences` |
| 窄表降级与末行 | `narrow_and_overflow_tables_preserve_values_and_final_newline` |
| 复制指定回复 | `copy_selects_the_nth_reply_and_rejects_bad_counts` |
| 剪贴板程序无响应 | `local_copy_tries_each_program_in_order_and_gives_up_on_silent_ones` |
| 终端粘贴控制符清理 | `sanitize_paste_preserves_tab_normalizes_cr_and_strips_ansi` |
| Windows 粘贴不提交额外指令 | `paste_cannot_submit_a_following_command_or_approval` |
| 多行提示换行 | `multiline_prompt_wraps_instead_of_horizontal_scrolling` |
| 问答框窄屏输入 | `question_custom_input_stays_visible_in_narrow_window_and_inline_bounds_height` |
| 中日韩字符状态行 | `inline_cjk_ambiguous_slack_prevents_status_wrap` |
| 底栏差量刷新 | `inline_footer_inplace_diff_avoids_clearing_unchanged_status_row` |
| Inline 缩放清除旧行 | `inline_resize_clears_every_reflowed_row_at_the_bottom` |
| 输入框切换清除任务分隔符 | `plain_input_erases_agent_divider_and_restores_status` |
| 任务坞列宽和完成态 | `r43_task_divider_respects_cells_and_completion` |
| 思考文字无框线复制 | `thinking_soft_wraps_without_copying_rails` |
| Slash 选择器恢复 | `slash_picker_esc_hides_and_tab_or_typing_reopens_like_agy` |
| 语言菜单检索 | `language_picker_shows_all_languages_and_filters_by_code_or_name` |
| 翻译占位符与列完整性 | `every_table_is_sorted_has_the_shared_key_list_and_matching_placeholders` |
| 横幅保留完整 agents 字段 | `banner_keeps_agent_count_with_its_label` |
