import { describe, expect, it, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import axios from 'axios';
import NewAbBenchmarkModal from '../NewAbBenchmarkModal';

vi.mock('axios');
const mockedAxios = vi.mocked(axios, true);

describe('NewAbBenchmarkModal', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockedAxios.get.mockResolvedValue({ data: { data: { scorers: ['parakeet-tdt'] } } });
  });

  it('pre-selects up to 2 active workers, creates suite + experiment + runs, and calls onLaunched', async () => {
    mockedAxios.post
      .mockResolvedValueOnce({ data: { data: { id: 'suite-123' } } })
      .mockResolvedValueOnce({ data: { data: { id: 'exp-456' } } })
      .mockResolvedValueOnce({ data: { data: { status: 'running' } } });

    const onLaunched = vi.fn();
    render(
      <NewAbBenchmarkModal
        workers={[
          { id: 'w1', status: 'active', pipeline_name: 'Pocket Base', pipeline_config_hash: 'h1', tags: ['pocket-base'] },
          { id: 'w2', status: 'active', pipeline_name: 'Pocket WER-RL', pipeline_config_hash: 'h2', tags: ['pocket-wer-rl'] },
          { id: 'w3', status: 'dead', pipeline_name: 'Dead Worker', tags: ['dead'] },
        ]}
        isDark={true}
        onClose={vi.fn()}
        onLaunched={onLaunched}
      />,
    );

    expect(screen.getByText('Pocket Base')).toBeInTheDocument();
    expect(screen.getByText('Pocket WER-RL')).toBeInTheDocument();
    expect(screen.queryByText('Dead Worker')).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /create & run/i }));

    await waitFor(() => {
      expect(onLaunched).toHaveBeenCalledWith('exp-456');
    });
    expect(mockedAxios.post).toHaveBeenCalledTimes(3);
  });
});
