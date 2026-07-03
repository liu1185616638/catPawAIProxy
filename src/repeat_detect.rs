//! 流式输出重复检测模块
//!
//! 当 LLM 陷入循环重复输出相同内容时，此模块检测重复并提前终止流。
//!
//! ## 检测策略
//!
//! 1. 追踪已输出的完整内容
//! 2. 每隔 `check_interval` 个字符，取末尾 `min_block` 个字符作为"指纹"
//! 3. 统计该指纹在完整内容中出现的次数
//! 4. 如果重复次数达到 `max_repeats`，返回 true 表示应停止输出
//!
//! ## 为什么不用更复杂的算法
//!
//! - LLM 重复通常是大段文本的完整复制（段落级重复）
//! - 简单的子串匹配即可有效检测，无需 Rabin-Karp 等高级算法
//! - 性能开销小，不会影响流式输出的延迟

/// 流式输出重复检测器
pub struct RepeatDetector {
    /// 已输出内容的完整文本
    content: String,
    /// 每隔多少个字符检测一次
    check_interval: usize,
    /// 上次检测时的内容长度
    last_check_len: usize,
    /// 检测重复的最小块大小（字符数）
    min_block: usize,
    /// 最大允许重复次数（达到此值则判定为重复）
    max_repeats: usize,
    /// 是否已检测到重复
    detected: bool,
}

impl RepeatDetector {
    /// 创建新的重复检测器
    pub fn new() -> Self {
        Self {
            content: String::new(),
            check_interval: 80,
            last_check_len: 0,
            min_block: 60,
            max_repeats: 3,
            detected: false,
        }
    }

    /// 添加新输出的文本，并检测是否出现重复
    ///
    /// 返回 `true` 表示检测到重复，应停止输出。
    /// 返回 `false` 表示正常，可继续输出。
    pub fn push(&mut self, text: &str) -> bool {
        if self.detected {
            return true;
        }

        self.content.push_str(text);

        // 内容太短时不检测
        if self.content.len() < self.min_block * 3 {
            return false;
        }

        // 按间隔检测，避免每个 chunk 都做字符串搜索
        if self.content.len() < self.last_check_len + self.check_interval {
            return false;
        }

        self.last_check_len = self.content.len();

        // 取末尾 min_block 个字符作为指纹
        // 使用 floor_char_boundary 确保 UTF-8 安全
        let block_start = self.content.len().saturating_sub(self.min_block);
        let block_start = self.content.floor_char_boundary(block_start);
        let block = &self.content[block_start..];

        // 如果指纹太短（可能全是空白），跳过
        if block.trim().len() < 20 {
            return false;
        }

        // 统计指纹在完整内容中出现的次数
        let count = self.content.matches(block).count();

        if count >= self.max_repeats {
            tracing::warn!(
                "[RepeatDetector] 检测到重复输出: 指纹长度={}, 出现次数={}, 内容长度={}",
                block.len(),
                count,
                self.content.len()
            );
            self.detected = true;
            return true;
        }

        false
    }

    /// 获取已输出的完整内容
    #[allow(dead_code)]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// 是否已检测到重复
    #[allow(dead_code)]
    pub fn is_detected(&self) -> bool {
        self.detected
    }
}

impl Default for RepeatDetector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_repeat_short_content() {
        let mut detector = RepeatDetector::new();
        // 短内容不应触发重复检测
        assert!(!detector.push("这是一段简短的文本"));
        assert!(!detector.push("，继续添加一些内容。"));
    }

    #[test]
    fn test_detect_repeat() {
        let mut detector = RepeatDetector::new();
        // 模拟模型重复输出同一段文字
        let paragraph = "这是一段被模型重复输出的文本内容，长度超过最小检测块的要求，用于触发重复检测机制。";
        
        // 第一次输出
        detector.push(paragraph);
        assert!(!detector.is_detected());
        
        // 第二次输出（重复）
        detector.push(paragraph);
        // 内容可能还不够长，继续添加
        if !detector.is_detected() {
            // 第三次输出（重复）
            detector.push(paragraph);
        }
        
        assert!(detector.is_detected());
    }

    #[test]
    fn test_no_false_positive() {
        let mut detector = RepeatDetector::new();
        // 不同内容不应触发重复检测
        let texts = [
            "这是第一段完全不同的文本内容，描述了项目的架构和功能。",
            "这是第二段内容，讨论了不同的主题，包括性能优化建议。",
            "第三段文本继续分析其他方面，如安全性和可维护性。",
        ];
        for t in &texts {
            detector.push(t);
            assert!(!detector.is_detected(), "误报: 不同内容被判定为重复");
        }
    }

    #[test]
    fn test_utf8_safe() {
        let mut detector = RepeatDetector::new();
        // 确保中文字符不会导致 panic
        let text = "中文内容测试🌍αβγδ";
        detector.push(text);
        detector.push(text);
        detector.push(text);
        // 不应 panic
        assert!(detector.content().len() > 0);
    }
}
