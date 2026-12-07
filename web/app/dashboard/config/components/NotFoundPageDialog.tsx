"use client"

import { useEffect, useState } from "react"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Textarea } from "@/components/ui/textarea"

interface NotFoundPageDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  html: string
  onApply: (html: string) => void
}

// NotFoundPageDialog 编辑 404 页面的 HTML; 全部开启该功能的路径共用一份
export default function NotFoundPageDialog({ open, onOpenChange, html, onApply }: NotFoundPageDialogProps) {
  const [draft, setDraft] = useState(html)

  useEffect(() => {
    if (open) setDraft(html)
  }, [open, html])

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>404 页面内容</DialogTitle>
          <DialogDescription>
            所有开启「自定义 404 页面」的路径共用。填完整的 HTML, 样式写在页面里; 留空使用内置页面。上限 64KB。
          </DialogDescription>
        </DialogHeader>
        <Textarea
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          placeholder="<!doctype html>"
          spellCheck={false}
          aria-label="404 页面 HTML"
          className="h-80 resize-none font-mono"
        />
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            取消
          </Button>
          <Button
            onClick={() => {
              onApply(draft.trim())
              onOpenChange(false)
            }}
          >
            确定
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
